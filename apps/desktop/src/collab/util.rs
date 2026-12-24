#![forbid(unsafe_code)]

//! Small formatting helpers shared by the collaboration UI (no CAD math here).

use egui::Color32;
use inventia_protocol::cloud::{
    DocOwner, DocSyncState, Permissions, Principal, RemoteConnState, ShareRole, LOCAL_REMOTE_ID,
};

pub const ACCENT: Color32 = Color32::from_rgb(64, 156, 230);
pub const SUCCESS: Color32 = Color32::from_rgb(64, 196, 120);
pub const WARN: Color32 = Color32::from_rgb(236, 190, 40);
pub const DANGER: Color32 = Color32::from_rgb(228, 84, 68);
pub const MUTED: Color32 = Color32::from_rgb(140, 148, 160);

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// "just now", "5 min ago", "3 h ago", "2 d ago", or an ISO date for older timestamps.
pub fn relative_time(ms: i64) -> String {
    if ms <= 0 {
        return "-".to_string();
    }
    let delta_s = (now_ms() - ms) / 1000;
    if delta_s < 45 {
        "just now".to_string()
    } else if delta_s < 3600 {
        format!("{} min ago", (delta_s / 60).max(1))
    } else if delta_s < 86_400 {
        format!("{} h ago", delta_s / 3600)
    } else if delta_s < 7 * 86_400 {
        format!("{} d ago", delta_s / 86_400)
    } else {
        iso_date(ms)
    }
}

/// `YYYY-MM-DD` (UTC) for a unix-epoch millisecond timestamp.
pub fn iso_date(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Up to two uppercase ASCII initials from a display name or email.
pub fn initials(display_name: &str, email: &str) -> String {
    let src = if display_name.trim().is_empty() {
        email.split('@').next().unwrap_or(email)
    } else {
        display_name
    };
    let mut out: String = src
        .split(|c: char| c.is_whitespace() || c == '.' || c == '_' || c == '-')
        .filter_map(|w| w.chars().find(|c| c.is_ascii_alphanumeric()))
        .take(2)
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if out.is_empty() {
        out.push('?');
    }
    out
}

/// Stable color for a user/session string.
pub fn avatar_color(key: &str) -> Color32 {
    const PALETTE: [Color32; 8] = [
        Color32::from_rgb(52, 152, 219),
        Color32::from_rgb(155, 89, 182),
        Color32::from_rgb(26, 188, 156),
        Color32::from_rgb(230, 126, 34),
        Color32::from_rgb(231, 76, 60),
        Color32::from_rgb(241, 196, 15),
        Color32::from_rgb(46, 204, 113),
        Color32::from_rgb(149, 165, 166),
    ];
    let h = key.bytes().fold(2_166_136_261_u32, |h, b| (h ^ u32::from(b)).wrapping_mul(16_777_619));
    PALETTE[(h as usize) % PALETTE.len()]
}

pub fn short_hash(h: &str) -> &str {
    &h[..h.len().min(8)]
}

pub fn owner_label(owner: &DocOwner) -> String {
    match owner {
        DocOwner::User { email, .. } => email.clone(),
        DocOwner::Team { name, .. } => format!("Team {name}"),
    }
}

pub fn principal_label(p: &Principal) -> String {
    match p {
        Principal::User { email, .. } => email.clone(),
        Principal::Team { name, .. } => format!("Team {name}"),
        Principal::Public => "Everyone on this server".to_string(),
    }
}

/// Badge text + color for a document's sync state. `remote_online` = its hub is reachable.
pub fn sync_badge(state: &DocSyncState, remote_id: &str, remote_online: bool) -> (String, Color32) {
    match state {
        DocSyncState::LocalOnly => ("Local".into(), MUTED),
        DocSyncState::Synced if remote_id == LOCAL_REMOTE_ID => ("Local".into(), MUTED),
        DocSyncState::Synced if !remote_online => ("Offline copy".into(), MUTED),
        DocSyncState::Synced => ("Synced".into(), SUCCESS),
        DocSyncState::PendingUpload { commits } => (format!("Pending {commits}"), WARN),
        DocSyncState::UpdateAvailable => ("Update available".into(), ACCENT),
        DocSyncState::NotCached => ("Not cached (offline)".into(), MUTED),
        DocSyncState::Conflict { branch } => (format!("Conflict: {branch}"), DANGER),
        DocSyncState::Error { .. } => ("Sync error".into(), DANGER),
    }
}

/// `true` when a connection error means the address answered but nothing listens on that port
/// (Windows `os error 10061`, Linux `111`, macOS `61`; the OS text itself may be localized).
pub fn is_connection_refused(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    ["os error 10061)", "os error 111)", "os error 61)", "connection refused"].iter().any(|p| m.contains(p))
}

/// Text for a hub that cannot be reached at `address`: a refused connection says that
/// no hub listens there and how to start one; anything else keeps the system's message.
pub fn unreachable_message(address: &str, message: &str) -> String {
    if is_connection_refused(message) {
        format!(
            "Nothing is listening at {address}. Start a hub there with `inventia-server --hub`, or on that \
             computer use \"Host a server on this computer\" with \"Visible on local network\" ticked (a plain \
             `inventia-server` is a node, not a hub)."
        )
    } else {
        format!("Unreachable: {message}")
    }
}

/// Badge text + colour for a hub connection state; `address` is the hub's `host:port`.
pub fn remote_state_label(state: &RemoteConnState, address: &str) -> (String, Color32) {
    match state {
        RemoteConnState::Disconnected => ("Disconnected".into(), MUTED),
        RemoteConnState::Connecting => ("Connecting...".into(), WARN),
        RemoteConnState::Connected => ("Connected - not signed in".into(), ACCENT),
        RemoteConnState::SignedIn => ("Signed in".into(), SUCCESS),
        RemoteConnState::Unreachable { message } => (unreachable_message(address, message), DANGER),
        RemoteConnState::AuthFailed { message } => (format!("Sign-in failed: {message}"), DANGER),
        RemoteConnState::PasswordChangeRequired => ("Temporary password - change it to continue".into(), WARN),
    }
}

pub fn permission_hint(p: Permissions) -> &'static str {
    if p.contains(Permissions::MANAGE) {
        "Owner"
    } else if p.can_edit() {
        "Can edit"
    } else if p.contains(Permissions::COMMENT) {
        "Can comment"
    } else if p.can_view() {
        "View only"
    } else {
        "No access"
    }
}

pub const SHARE_ROLES: [ShareRole; 5] =
    [ShareRole::Viewer, ShareRole::ViewerImport, ShareRole::Commenter, ShareRole::Editor, ShareRole::CoOwner];

/// Normalizes a user-typed hub address, appending the default hub port when missing.
pub fn normalize_hub_address(input: &str, default_port: u16) -> Option<String> {
    let s = input.trim();
    if s.is_empty() || s.contains(char::is_whitespace) {
        return None;
    }
    // IPv6 literal in brackets, or host:port.
    if s.starts_with('[') {
        return Some(if s.contains("]:") { s.to_string() } else { format!("{s}:{default_port}") });
    }
    match s.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && port.parse::<u16>().is_ok() => Some(s.to_string()),
        Some(_) => None,
        None => Some(format!("{s}:{default_port}")),
    }
}

/// A small colored pill label.
pub fn badge(ui: &mut egui::Ui, text: impl Into<String>, color: Color32) -> egui::Response {
    let text = text.into();
    egui::Frame::new()
        .fill(color.gamma_multiply(0.18))
        .stroke(egui::Stroke::new(1.0_f32, color.gamma_multiply(0.7)))
        .corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).size(11.0).color(color));
        })
        .response
}

/// Circular initials avatar. Returns the clickable response.
pub fn avatar(ui: &mut egui::Ui, initials: &str, color: Color32, size: f32, highlighted: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::click());
    let painter = ui.painter_at(rect.expand(2.0));
    painter.circle_filled(rect.center(), size * 0.5, color);
    if highlighted {
        painter.circle_stroke(rect.center(), size * 0.5 + 1.0, egui::Stroke::new(2.0_f32, Color32::WHITE));
    }
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        initials,
        egui::FontId::proportional(size * 0.42),
        Color32::WHITE,
    );
    resp
}

/// Profile picture texture of a hub `UserInfo::avatar_png` (decoded once per context and
/// picture; `None` for bytes that are not a PNG).
pub fn avatar_texture(ctx: &egui::Context, png: &[u8]) -> Option<egui::TextureHandle> {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    png.hash(&mut h);
    let id = egui::Id::new(("avatar_texture", h.finish()));
    if let Some(t) = ctx.data(|d| d.get_temp::<Option<egui::TextureHandle>>(id)) {
        return t;
    }
    let tex = image::load_from_memory_with_format(png, image::ImageFormat::Png).ok().map(|img| {
        let rgba = img.to_rgba8();
        let size = [rgba.width() as usize, rgba.height() as usize];
        let image = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
        ctx.load_texture("avatar", image, egui::TextureOptions::LINEAR)
    });
    ctx.data_mut(|d| d.insert_temp(id, tex.clone()));
    tex
}

/// Round avatar of an account: its profile picture when it has one, else coloured initials.
pub fn user_avatar(ui: &mut egui::Ui, user: &inventia_protocol::cloud::UserInfo, size: f32) -> egui::Response {
    if let Some(tex) = user.avatar_png.as_deref().and_then(|png| avatar_texture(ui.ctx(), png)) {
        return ui.add(
            egui::Image::new(&tex)
                .fit_to_exact_size(egui::vec2(size, size))
                .corner_radius(size * 0.5)
                .sense(egui::Sense::click()),
        );
    }
    avatar(ui, &initials(&user.display_name, &user.email), avatar_color(&user.email), size, false)
}

/// Why `bytes` cannot be uploaded as a profile picture (`None` = it can): PNG or JPEG, at most
/// `MAX_AVATAR_UPLOAD_BYTES`. The hub checks again and re-encodes.
pub fn avatar_upload_problem(bytes: &[u8]) -> Option<String> {
    use inventia_protocol::cloud::MAX_AVATAR_UPLOAD_BYTES;
    let png = bytes.starts_with(&[0x89, b'P', b'N', b'G']);
    let jpeg = bytes.starts_with(&[0xFF, 0xD8, 0xFF]);
    if bytes.len() > MAX_AVATAR_UPLOAD_BYTES {
        Some(format!("The picture is larger than {} KiB", MAX_AVATAR_UPLOAD_BYTES / 1024))
    } else if !png && !jpeg {
        Some("Choose a PNG or JPEG picture".into())
    } else {
        None
    }
}

/// Empty-state block with a title and guidance text.
pub fn empty_state(ui: &mut egui::Ui, title: &str, guidance: &str) {
    ui.add_space(24.0);
    ui.vertical_centered(|ui| {
        ui.label(egui::RichText::new(title).size(16.0).strong());
        ui.add_space(4.0);
        ui.label(egui::RichText::new(guidance).color(MUTED));
    });
    ui.add_space(24.0);
}

/// True when Enter was pressed this frame (for dialog submit).
pub fn enter_pressed(ui: &egui::Ui) -> bool {
    ui.input(|i| i.key_pressed(egui::Key::Enter))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_date_known_values() {
        assert_eq!(iso_date(0), "1970-01-01");
        assert_eq!(iso_date(951_782_400_000), "2000-02-29");
        assert_eq!(iso_date(1_794_528_000_000), "2026-11-13");
    }

    #[test]
    fn initials_from_name_or_email() {
        assert_eq!(initials("Ada Lovelace", "ada@x.io"), "AL");
        assert_eq!(initials("", "john.smith@x.io"), "JS");
        assert_eq!(initials("  ", "@"), "?");
    }

    #[test]
    fn hub_address_normalization() {
        assert_eq!(normalize_hub_address("hub.lan", 7979).as_deref(), Some("hub.lan:7979"));
        assert_eq!(normalize_hub_address("10.0.0.2:9000", 7979).as_deref(), Some("10.0.0.2:9000"));
        assert_eq!(normalize_hub_address("[::1]", 7979).as_deref(), Some("[::1]:7979"));
        assert_eq!(normalize_hub_address("bad host", 7979), None);
        assert_eq!(normalize_hub_address("host:notaport", 7979), None);
    }

    /// A refused hub address says nothing listens there and how to start a hub; other
    /// errors keep their text.
    #[test]
    fn refused_hub_address_explains_what_to_start() {
        let refused = "Unreachable: Es konnte keine Verbindung hergestellt werden, da der Zielcomputer die Verbindung verweigerte. (os error 10061)";
        let m = unreachable_message("192.168.1.5:7979", refused);
        assert!(m.starts_with("Nothing is listening at 192.168.1.5:7979."), "{m}");
        assert!(m.contains("inventia-server --hub") && m.contains("Visible on local network"), "{m}");
        assert!(is_connection_refused("connect 10.0.0.2:7979: Connection refused (os error 111)"));
        assert!(is_connection_refused("Connection refused (os error 61)"));
        let other = unreachable_message("hub.lan:7979", "timed out (os error 10060)");
        assert_eq!(other, "Unreachable: timed out (os error 10060)");
        let (label, _) = remote_state_label(&RemoteConnState::Unreachable { message: refused.into() }, "192.168.1.5:7979");
        assert!(label.starts_with("Nothing is listening"), "{label}");
    }

    #[test]
    fn sync_badges() {
        let (t, _) = sync_badge(&DocSyncState::PendingUpload { commits: 3 }, "r1", true);
        assert_eq!(t, "Pending 3");
        let (t, _) = sync_badge(&DocSyncState::Conflict { branch: "main-offline".into() }, "r1", true);
        assert_eq!(t, "Conflict: main-offline");
        let (t, _) = sync_badge(&DocSyncState::Synced, LOCAL_REMOTE_ID, true);
        assert_eq!(t, "Local");
    }
}
