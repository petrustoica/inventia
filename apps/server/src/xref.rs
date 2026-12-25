//! Cross-document references (Derived features and assembly instances pointing at another vault
//! document via `inventia://<doc>/<commit>[?branch=b]` URIs stored in `external_doc_path`).
//!
//! - Inserting from another document pins a named **version** (or an explicit commit). Pinned
//!   references are evaluated at exactly that commit and never change when the source workspace is
//!   edited. Only an explicit "live link" (`follow_branch`) tracks a branch head.
//! - `ReferenceUpdates` ("update available") is reported only for pinned references, and only when
//!   a NEWER VERSION of the source exists. Live links update automatically and never prompt.
//! - The referenced tab is evaluated from the vault state at the pinned commit (or the local head
//!   of the followed branch) with a temporary kernel. Configuration overrides replace configurable
//!   variables; dependent variables and every feature parameter expression (`depth_expr`,
//!   `offset_expr`, sketch dimension expressions) are re-evaluated from the overridden table.
//! - Nested Derived features inside the source are resolved recursively (depth <= 16, cycle
//!   detection on `(doc, commit, tab)`).
//! - Results are cached in a shared LRU keyed by `(commit, tab, overrides)`. Pinned commits are
//!   immutable, so cache entries are never stale; anything that followed a branch head is not
//!   cached.
//! - Missing objects are never fetched while a session lock is held: the resolver asks the sync
//!   manager for a background fetch and flags the engine (`xref_pending`); the node rebuilds the
//!   session when the objects arrive. Callers that are NOT holding locks (open, insert) prefetch
//!   synchronously via `Node::prefetch_refs_blocking`.
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use inventia_kernel::OcctKernel;
use inventia_protocol::cloud::{
    DocumentState, ExternalDocRef, LOCAL_REMOTE_ID, ObjectHash, OutlinePart, OutlineTab, Permissions,
    ReferenceUpdate,
};
use inventia_protocol::{ClientRequest, DerivedData, FeatureNode, PartBody, StudioTabId};
use inventia_vault::Vault;
use log::warn;

use crate::util::Lru;

pub const MAX_REFERENCE_DEPTH: usize = 16;
const CACHE_ENTRIES: usize = 64;

type CacheKey = (ObjectHash, StudioTabId, String);
type FetchFn = Arc<dyn Fn(&str, &str) + Send + Sync>;
type PermsFn = Arc<dyn Fn(&inventia_vault::DocRecord) -> Permissions + Send + Sync>;

pub struct Resolver {
    vault: Arc<Vault>,
    cache: Mutex<Lru<CacheKey, Arc<Vec<PartBody>>>>,
    fetcher: Mutex<Option<FetchFn>>,
    perms: Mutex<Option<PermsFn>>,
}

fn overrides_key(overrides: &[(String, f64)]) -> String {
    let mut v: Vec<String> = overrides.iter().map(|(k, x)| format!("{k}={:016x}", x.to_bits())).collect();
    v.sort();
    v.join("&")
}

impl Resolver {
    pub fn new(vault: Arc<Vault>) -> Self {
        Self { vault, cache: Mutex::new(Lru::new(CACHE_ENTRIES)), fetcher: Mutex::new(None), perms: Mutex::new(None) }
    }

    /// Install the background fetch hook `(doc_id, commit)` (the sync manager).
    pub fn set_background_fetcher(&self, f: FetchFn) {
        *self.fetcher.lock().unwrap_or_else(|p| p.into_inner()) = Some(f);
    }

    /// Install the permission source (the node: permissions of the account signed in on the
    /// document's hub). Without one only local documents can be linked.
    pub fn set_permission_source(&self, f: PermsFn) {
        *self.perms.lock().unwrap_or_else(|p| p.into_inner()) = Some(f);
    }

    fn request_fetch(&self, doc_id: &str, commit: &str) {
        let f = self.fetcher.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(f) = f {
            f(doc_id, commit);
        }
    }

    pub fn vault(&self) -> &Arc<Vault> {
        &self.vault
    }

    /// Commit a reference currently resolves to; `bool` = follows a moving branch head.
    pub fn commit_for(&self, r: &ExternalDocRef) -> (ObjectHash, bool) {
        if let Some(b) = &r.follow_branch
            && let Ok(Some(h)) = self.vault.branch_head(&r.doc_id, b)
        {
            return (h, true);
        }
        (r.commit.clone(), r.follow_branch.is_some())
    }

    /// Permission to link the source document (local documents: everything).
    pub fn link_permission(&self, doc_id: &str) -> Result<(), String> {
        match self.vault.get_document(doc_id) {
            Ok(Some(rec)) => {
                let perms = self.perms.lock().unwrap_or_else(|p| p.into_inner()).clone();
                let can_link = rec.remote_id == LOCAL_REMOTE_ID || perms.is_some_and(|f| f(&rec).contains(Permissions::LINK));
                if can_link {
                    Ok(())
                } else {
                    Err(format!("You do not have permission to link \"{}\"", rec.name))
                }
            }
            Ok(None) => Err("Referenced document is not available on this computer".to_string()),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Top-level entry used by `ServerEngine::evaluate_source_parts_checked`.
    pub fn resolve_path(
        &self,
        uri: &str,
        tab_id: StudioTabId,
        overrides: &[(String, f64)],
        pending: &AtomicBool,
    ) -> Result<Vec<PartBody>, String> {
        let r = ExternalDocRef::parse(uri).ok_or_else(|| format!("Malformed document reference \"{uri}\""))?;
        let mut stack = Vec::new();
        self.resolve_ref(&r, tab_id, overrides, 0, &mut stack, pending, true)
            .map(|(p, _)| p.as_ref().clone())
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_ref(
        &self,
        r: &ExternalDocRef,
        tab_id: StudioTabId,
        overrides: &[(String, f64)],
        depth: usize,
        stack: &mut Vec<(String, ObjectHash, StudioTabId)>,
        pending: &AtomicBool,
        check_link: bool,
    ) -> Result<(Arc<Vec<PartBody>>, bool), String> {
        if depth > MAX_REFERENCE_DEPTH {
            return Err(format!("Reference chain deeper than {MAX_REFERENCE_DEPTH} documents"));
        }
        if check_link
            && let Err(e) = self.link_permission(&r.doc_id) {
                if matches!(self.vault.get_document(&r.doc_id), Ok(None)) {
                    pending.store(true, Ordering::Relaxed);
                    self.request_fetch(&r.doc_id, &r.commit);
                }
                return Err(e);
            }
        let (commit, volatile) = self.commit_for(r);
        let frame = (r.doc_id.clone(), commit.clone(), tab_id);
        if stack.contains(&frame) {
            return Err("Circular document reference".to_string());
        }
        // The key holds the RESOLVED commit, so a branch-following reference is cached per head
        // too (it re-evaluates only when the head moves). Entries are only stored when no
        // NESTED reference follows a branch (that would not be captured by this key).
        let key = (commit.clone(), tab_id, overrides_key(overrides));
        if let Some(hit) = self.cache.lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
            return Ok((hit, volatile));
        }
        let state = match self.vault.state_at(&commit) {
            Ok(s) => s,
            Err(e) => {
                pending.store(true, Ordering::Relaxed);
                self.request_fetch(&r.doc_id, &commit);
                return Err(format!("referenced version is not available offline yet ({e}); fetching"));
            }
        };
        stack.push(frame);
        let res = self.evaluate_tab_in_state(&state, &r.doc_id, &commit, tab_id, overrides, depth, stack, pending);
        stack.pop();
        let (parts, nested_volatile) = res?;
        let parts = Arc::new(parts);
        if !nested_volatile {
            self.cache.lock().unwrap_or_else(|p| p.into_inner()).put(key, Arc::clone(&parts));
        }
        let volatile = volatile || nested_volatile;
        Ok((parts, volatile))
    }

    /// Evaluate one Part Studio tab of a stored document state (nested references resolved
    /// relative to `doc_id`/`commit`).
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_tab_in_state(
        &self,
        state: &DocumentState,
        doc_id: &str,
        commit: &str,
        tab_id: StudioTabId,
        overrides: &[(String, f64)],
        depth: usize,
        stack: &mut Vec<(String, ObjectHash, StudioTabId)>,
        pending: &AtomicBool,
    ) -> Result<(Vec<PartBody>, bool), String> {
        let tab = state
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .ok_or_else(|| format!("Tab #{tab_id} not found in referenced document"))?;
        if !tab.kind.is_part_studio() {
            return Err(format!("\"{}\" is not a Part Studio; only Part Studio parts can be referenced", tab.name));
        }
        // Not a partial result: it would be cached and show up as silently missing parts.
        if !crate::untrusted_scripts(&tab.features).is_empty() {
            return Err(format!("\"{}\" contains a Python script that is not trusted on this computer; open that document to review it", tab.name));
        }
        let mut volatile = false;
        let mut parts = evaluate_part_studio(&tab.features, &tab.part_ids, &tab.variables, overrides, |d: &DerivedData| {
            let nested = match &d.external_doc_path {
                None => ExternalDocRef { doc_id: doc_id.to_string(), commit: commit.to_string(), follow_branch: None },
                Some(p) => match ExternalDocRef::parse(p) {
                    Some(r) => r,
                    None => return Err(format!("Unsupported reference \"{p}\" (only inventia:// document references)")),
                },
            };
            // Same-document nested refs need no extra LINK check.
            let check = nested.doc_id != doc_id;
            let (p, v) = self.resolve_ref(&nested, d.source_tab_id, &d.config_overrides, depth + 1, stack, pending, check)?;
            volatile |= v;
            Ok(p.as_ref().clone())
        })?;
        for p in &mut parts {
            if let Some((_, c)) = tab.part_colors.iter().find(|(id, _)| *id == p.part_id) {
                p.color_rgba = *c;
            }
            if let Some((_, n)) = tab.part_names.iter().find(|(id, _)| *id == p.part_id) {
                p.name = n.clone();
            }
            if let Some((_, m)) = tab.part_materials.iter().find(|(id, _)| *id == p.part_id) {
                p.material = Some(m.clone());
            }
            p.mate_references = tab.mate_references.iter().filter(|m| m.part_id == p.part_id).cloned().collect();
        }
        Ok((parts, volatile))
    }

    /// Parts of every Part Studio tab of a document state, for the insert dialog.
    pub fn outline_tabs(&self, doc_id: &str, commit: &str, state: &DocumentState) -> Vec<OutlineTab> {
        let pending = AtomicBool::new(false);
        let mut out = Vec::new();
        for tab in &state.tabs {
            let parts = if !tab.kind.is_part_studio() {
                Vec::new()
            } else {
                let r = ExternalDocRef { doc_id: doc_id.to_string(), commit: commit.to_string(), follow_branch: None };
                let mut stack = Vec::new();
                match self.resolve_ref(&r, tab.id, &[], 0, &mut stack, &pending, false) {
                    Ok((parts, _)) => parts
                        .iter()
                        .map(|p| {
                            let (mn, mx) = match &p.mesh.bounds {
                                Some(b) => ([b.min.x, b.min.y, b.min.z], [b.max.x, b.max.y, b.max.z]),
                                None => ([0.0; 3], [0.0; 3]),
                            };
                            OutlinePart {
                                part_id: p.part_id,
                                name: p.name.clone(),
                                color_rgba: p.color_rgba,
                                bounds_min_mm: mn,
                                bounds_max_mm: mx,
                                volume_mm3: p.mass_props.volume_mm3,
                            }
                        })
                        .collect(),
                    Err(e) => {
                        warn!("Outline evaluation of tab {} failed: {e}", tab.id);
                        Vec::new()
                    }
                }
            };
            out.push(OutlineTab {
                tab_id: tab.id,
                name: tab.name.clone(),
                kind: tab.kind,
                parts,
                configurable_variables: {
                    let mut vars = tab.variables.clone();
                    evaluate_variables(&mut vars);
                    vars.into_iter().filter(|v| v.configurable).collect()
                },
            });
        }
        out
    }

    /// Pinned external references for which a NEWER VERSION of the source document exists.
    ///
    /// - Live links (`follow_branch`) are never reported: they already track the branch head.
    /// - New workspace commits are never reported: only named versions count.
    /// - A version is "newer" when it was created after the pinned version (pinned commit is a
    ///   version) on the same branch or descends from the pinned commit; for a pin on a plain
    ///   commit, any version that descends from it.
    pub fn reference_updates(&self, state_refs: &[RefItem]) -> Vec<ReferenceUpdate> {
        let mut out = Vec::new();
        for item in state_refs {
            let r = &item.reference;
            if r.follow_branch.is_some() {
                continue;
            }
            let Ok(refs) = self.vault.refs(&r.doc_id) else { continue };
            let pinned = refs.versions.iter().filter(|v| v.commit == r.commit).max_by_key(|v| v.created_at_ms);
            let best = refs
                .versions
                .iter()
                .filter(|v| v.commit != r.commit)
                .filter(|v| match pinned {
                    Some(p) => {
                        v.created_at_ms > p.created_at_ms
                            && (v.branch == p.branch || self.vault.is_ancestor(&r.commit, &v.commit).unwrap_or(false))
                    }
                    None => self.vault.is_ancestor(&r.commit, &v.commit).unwrap_or(false),
                })
                .max_by_key(|v| v.created_at_ms);
            let Some(v) = best else { continue };
            let source_doc_name = self
                .vault
                .get_document(&r.doc_id)
                .ok()
                .flatten()
                .map(|d| d.name)
                .unwrap_or_else(|| "Unknown document".to_string());
            out.push(ReferenceUpdate {
                item_id: item.item_id,
                is_instance: item.is_instance,
                item_name: item.item_name.clone(),
                source_doc_name,
                current: r.clone(),
                latest: ExternalDocRef { doc_id: r.doc_id.clone(), commit: v.commit.clone(), follow_branch: None },
                latest_label: v.name.clone(),
            });
        }
        out
    }

    /// Name of the version whose commit is `commit` (newest first), if any.
    pub fn version_name_at(&self, doc_id: &str, commit: &str) -> Option<String> {
        let refs = self.vault.refs(doc_id).ok()?;
        refs.versions.into_iter().filter(|v| v.commit == commit).max_by_key(|v| v.created_at_ms).map(|v| v.name)
    }
}

/// One external reference inside a document.
#[derive(Clone, Debug, PartialEq)]
pub struct RefItem {
    pub item_id: u64,
    pub is_instance: bool,
    pub item_name: String,
    pub reference: ExternalDocRef,
}

/// All `inventia://` references of an engine's tabs.
pub fn refs_in_engine(engine: &crate::ServerEngine) -> Vec<RefItem> {
    let mut out = Vec::new();
    for t in &engine.tabs {
        collect_refs(&t.features, &t.assembly_instances, &mut out);
    }
    out
}

/// All `inventia://` references of a stored state.
pub fn refs_in_state(state: &DocumentState) -> Vec<RefItem> {
    let mut out = Vec::new();
    for t in &state.tabs {
        collect_refs(&t.features, &t.assembly_instances, &mut out);
    }
    out
}

fn collect_refs(features: &[FeatureNode], instances: &[inventia_protocol::AssemblyInstance], out: &mut Vec<RefItem>) {
    for f in features {
        if let FeatureNode::Derived(d) = f
            && let Some(r) = d.external_doc_path.as_deref().and_then(ExternalDocRef::parse)
        {
            out.push(RefItem { item_id: d.id, is_instance: false, item_name: d.name.clone(), reference: r });
        }
    }
    for i in instances {
        if let Some(r) = i.external_doc_path.as_deref().and_then(ExternalDocRef::parse) {
            out.push(RefItem { item_id: i.instance_id, is_instance: true, item_name: i.name.clone(), reference: r });
        }
    }
}

/// References a request is about to add (prefetched before taking the session lock).
pub fn refs_in_request(req: &ClientRequest) -> Vec<ExternalDocRef> {
    let mut out = Vec::new();
    let mut push = |p: &Option<String>| {
        if let Some(r) = p.as_deref().and_then(ExternalDocRef::parse) {
            out.push(r);
        }
    };
    match req {
        ClientRequest::UpsertFeature { feature: FeatureNode::Derived(d) } => push(&d.external_doc_path),
        ClientRequest::UpsertAssemblyInstance { instance } => push(&instance.external_doc_path),
        ClientRequest::UpsertAssemblyInstances { instances, .. } => {
            for i in instances {
                push(&i.external_doc_path);
            }
        }
        _ => {}
    }
    out
}

/// Evaluate a Part Studio feature list with variables + configuration overrides on a temporary
/// kernel. `derived` resolves the source parts of each Derived feature (ids are re-mapped with
/// `ids::derived_part_id`). Nested errors are logged and skipped.
pub fn evaluate_part_studio(
    features: &[FeatureNode],
    part_ids: &[inventia_protocol::PartIdEntry],
    variables: &[inventia_math::StudioVariable],
    overrides: &[(String, f64)],
    mut derived: impl FnMut(&DerivedData) -> Result<Vec<PartBody>, String>,
) -> Result<Vec<PartBody>, String> {
    if features.is_empty() {
        return Ok(Vec::new());
    }
    let variables = apply_overrides(variables, overrides);

    let mut feats = features.to_vec();
    let mut temp_kernel = OcctKernel::new(0.15, 0.25);
    temp_kernel.part_ids = inventia_kernel::PartIds::from_entries(part_ids);
    let snap = temp_kernel.rebuild_with_variables(&mut feats, None, &variables);
    // Not a partial result: it would be cached.
    if inventia_kernel::work::is_cancelled() {
        return Err("stopped before it was finished".into());
    }
    let mut parts = snap.parts;
    for f in features {
        if let FeatureNode::Derived(d) = f {
            match derived(d) {
                Ok(src) => {
                    for mut p in src {
                        if !d.selected_part_ids.is_empty() && !d.selected_part_ids.contains(&p.part_id) {
                            continue;
                        }
                        let id = inventia_vault::ids::derived_part_id(d.id, p.part_id);
                        p.part_id = id;
                        for mc in &mut p.mate_references {
                            mc.part_id = id;
                        }
                        parts.retain(|q| q.part_id != id);
                        parts.push(p);
                    }
                }
                Err(e) => warn!("Nested reference \"{}\" failed: {e}", d.name),
            }
        }
    }
    Ok(parts)
}

/// Variable table with configuration overrides applied (names match with or without `#`,
/// case-insensitively) and every variable re-evaluated in dependency order, so variables that
/// depend on an overridden one follow it.
pub fn apply_overrides(
    variables: &[inventia_math::StudioVariable],
    overrides: &[(String, f64)],
) -> Vec<inventia_math::StudioVariable> {
    let mut variables = variables.to_vec();
    for (ov_name, ov_val) in overrides {
        let key = ov_name.trim().trim_start_matches('#');
        if key.is_empty() || !ov_val.is_finite() {
            continue;
        }
        if let Some(v) = variables.iter_mut().find(|v| v.name.trim_start_matches('#').eq_ignore_ascii_case(key)) {
            v.expression = format!("{ov_val}");
            v.value_mm = *ov_val;
        } else {
            variables.push(inventia_math::StudioVariable {
                name: key.to_string(),
                expression: format!("{ov_val}"),
                value_mm: *ov_val,
                is_angle: false,
                configurable: true,
            });
        }
    }
    evaluate_variables(&mut variables);
    variables
}

/// Evaluate a variable table in dependency order: a variable may reference any other variable
/// of the table regardless of row order (fixed-point iteration, bounded by the table size so
/// circular definitions cannot loop forever). Unparseable expressions keep their last value.
pub fn evaluate_variables(vars: &mut [inventia_math::StudioVariable]) {
    let mut table: Vec<(String, f64)> = vars.iter().map(|v| (v.name.clone(), v.value_mm)).collect();
    for _ in 0..=vars.len() {
        let mut changed = false;
        for (i, v) in vars.iter_mut().enumerate() {
            if let Ok(val) = inventia_math::eval_cad_expression(&v.expression, &table, v.is_angle)
                && val.is_finite()
                && val.to_bits() != v.value_mm.to_bits()
            {
                v.value_mm = val;
                table[i].1 = val;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

/// Expression text as stored on a feature: trimmed, `None` when empty.
pub fn normalize_expr(expr: Option<String>) -> Option<String> {
    expr.map(|e| e.trim().to_string()).filter(|e| !e.is_empty())
}
