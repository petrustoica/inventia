//! Pulling parts of an assembly by a point, the way a hand does.
//!
//! Every call goes on from where the parts stand (mates that hold there keep holding) and takes
//! small steps towards the pull. A step is kept only when the mates hold after it and it came
//! closer, so the parts never stand anywhere the mechanism cannot be: where it can go no
//! further, it stops.

use glam::DVec3;

use super::{AssemblyMateKind, AssemblyMateSpec, AssemblySolveInstance, Block, Dsu, MateFrame, Model, Pose, Problem, Pull, blocks_of, lm_solve, quat_to_euler_deg_near};

/// Longest way of one step.
const STEP_MM: f64 = 25.0;
const STEP_RAD: f64 = 0.17;
/// No part turns more than this in one call: the mates may also hold in another position (a rod
/// folded to the other side), but nothing leaps there.
const LEAP_RAD: f64 = 0.35;
/// Steps of one call; the next call goes on.
const STEPS: usize = 16;
const ITERS: usize = 14;
/// How far (1 = as much as is accepted) a step may leave mates that held exactly.
const HOLDS: f64 = 0.1;
/// Nearer than this is there.
const THERE: f64 = 1e-4;

/// What pulls on one instance.
#[derive(Clone, Debug, PartialEq)]
pub struct DragPull {
    pub id: u64,
    /// The point that is pulled, in the instance's own coordinates, mm.
    pub grab_local_mm: [f64; 3],
    /// Where that point should go.
    pub to_mm: [f64; 3],
    /// How the instance should stand, XYZ Euler degrees: what counts when `turning`, else only
    /// for what nothing holds.
    pub rotation_deg: [f64; 3],
    /// The instance is turned about the point, not pulled by it.
    pub turning: bool,
    /// Direction of view (zero: none). The cursor says nothing about the distance from the
    /// viewer, so the way along it hardly counts.
    pub along: [f64; 3],
}

impl Pull {
    /// From where the point should be to where it is; the way along the view counts little.
    pub(super) fn offset(&self, p: &Pose) -> DVec3 {
        let d = p.t + p.q * self.grab - self.to;
        d - self.along * (0.9 * d.dot(self.along))
    }

    fn turn_left(&self, p: &Pose) -> f64 {
        p.q.angle_between(self.turn)
    }
}

/// Moves `instances` towards the `pulls`. `rigid`: indices of instances that move as one body
/// (a subassembly). Returns `true` when it got closer and is not there yet: call again.
pub fn drag_assembly(instances: &mut [AssemblySolveInstance], rigid: &[Vec<usize>], mates: &[AssemblyMateSpec], pulls: &[DragPull]) -> bool {
    // What moves as one is one body: rigid groups, and parts that are fastened to each other. It
    // stands for its first member, with the connectors of the others.
    let all = Model::new(instances, mates);
    let everything = Problem { mates: &all.gmates, rels: &all.rels };
    let mut buf = Vec::new();
    let mut one = Dsu::new(all.poses.len());
    for g in rigid {
        g.windows(2).for_each(|w| one.union(w[0], w[1]));
    }
    let blocks: Vec<Block> = (0..all.gmates.len()).map(Block::Mate).chain((0..all.rels.len()).map(Block::Rel)).collect();
    let holding: Vec<Block> = blocks.into_iter().filter(|b| everything.block_misfit(b, &all.poses, &mut buf) <= 1.0).collect();
    for b in &holding {
        if let Block::Mate(i) = *b
            && all.gmates[i].kind == AssemblyMateKind::Fastened
        {
            one.union(all.gmates[i].a, all.gmates[i].b);
        }
    }
    let lead: Vec<usize> = (0..instances.len()).map(|k| one.find(k)).collect();
    // Fastened to the assembly origin itself (it comes after the instances, so it never leads).
    let origin = (all.poses.len() > instances.len()).then(|| one.find(instances.len()));
    let was: Vec<Pose> = instances.iter().map(|i| Pose::from_wire(i.translation_mm, i.rotation_deg)).collect();
    let index = |id: u64| instances.iter().position(|i| i.id == id);
    let seen_from_lead = |k: usize| was[lead[k]].inverse().mul(&was[k]);
    let mut specs = mates.to_vec();
    for m in specs.iter_mut().filter(|m| !m.is_movement_relation()) {
        for (id, frame) in [(&mut m.instance_a, &mut m.connector_a), (&mut m.instance_b, &mut m.connector_b)] {
            if let Some(k) = index(*id)
                && lead[k] != k
            {
                let (x, _, z) = frame.orthonormal_basis();
                let rel = seen_from_lead(k);
                let o = rel.t + rel.q * DVec3::from_array(frame.origin_local_mm);
                *frame = MateFrame::new(o.to_array(), (rel.q * z).to_array(), (rel.q * x).to_array());
                *id = instances[lead[k]].id;
            }
        }
    }
    let mut bodies: Vec<AssemblySolveInstance> = instances.to_vec();
    for k in 0..instances.len() {
        bodies[lead[k]].grounded |= instances[k].grounded || origin == Some(lead[k]);
        bodies[k].dragged = false;
    }
    // Between parts of one body there is nothing to solve.
    let inside: Vec<u64> = specs.iter().filter(|m| !m.is_movement_relation() && m.instance_a == m.instance_b).map(|m| m.id).collect();
    specs.retain(|m| !inside.contains(&m.id) && !m.movement_relation_info().is_some_and(|(_, a, b, _, _)| inside.contains(&a) || inside.contains(&b)));
    let model = Model::new(&bodies, &specs);
    let mut poses = model.poses.clone();

    let mut wanted: Vec<(usize, Pull, bool)> = Vec::new();
    for p in pulls {
        let Some(k) = index(p.id) else { continue };
        let i = lead[k];
        if model.hard[i] || wanted.iter().any(|w| w.0 == i) {
            continue;
        }
        let rel = seen_from_lead(k);
        let turn = Pose::from_wire([0.0; 3], p.rotation_deg).q * rel.q.conjugate();
        let pull = Pull {
            grab: rel.t + rel.q * DVec3::from_array(p.grab_local_mm),
            to: DVec3::from_array(p.to_mm),
            turn: turn.normalize(),
            along: DVec3::from_array(p.along).normalize_or_zero(),
            pos: 0.02,
            rot: 0.0,
        };
        if pull.to.is_finite() && pull.turn.is_finite() && pull.grab.is_finite() {
            wanted.push((i, pull, p.turning));
        }
    }

    let mut more = false;
    for &(i, pull, _) in &wanted {
        if !model.comps.iter().any(|c| c.contains(&i)) {
            poses[i] = Pose { t: pull.to - pull.turn * pull.grab, q: pull.turn };
        }
    }
    for comp in &model.comps {
        let mine: Vec<(usize, Pull, bool)> = wanted.iter().filter(|w| comp.contains(&w.0)).copied().collect();
        if !mine.is_empty() {
            more |= drag_component(&model, comp, &mine, &mut poses);
        }
    }

    let mut placed = all.poses.clone();
    for k in 0..instances.len() {
        let now = &poses[lead[k]];
        if now.same_as(&model.poses[lead[k]]) || !now.is_finite() {
            continue;
        }
        placed[k] = if lead[k] == k { *now } else { now.mul(&seen_from_lead(k)) };
    }
    // Whatever held before holds now, also what the bodies above do not know of (a gear whose
    // other wheel is fastened).
    if holding.iter().any(|b| everything.block_misfit(b, &placed, &mut buf) > 1.0) {
        return false;
    }
    for ((inst, p), old) in instances.iter_mut().zip(&placed).zip(&all.poses) {
        if !p.same_as(old) {
            inst.translation_mm = p.t.to_array();
            inst.rotation_deg = quat_to_euler_deg_near(p.q, inst.rotation_deg);
        }
    }
    more
}

fn drag_component(model: &Model, comp: &[usize], pulls: &[(usize, Pull, bool)], poses: &mut [Pose]) -> bool {
    let prob = Problem { mates: &model.gmates, rels: &model.rels };
    let mut buf = Vec::new();
    // What does not hold now is not made to hold by a drag.
    let mut blocks = blocks_of(&model.gmates, &model.rels, comp);
    blocks.retain(|b| prob.block_misfit(b, poses, &mut buf) <= 1.0);
    let allowed = prob.misfit(&blocks, poses, &mut buf).max(HOLDS);
    let held = model.gmates.iter().any(|g| (comp.contains(&g.a) && model.hard[g.b]) || (comp.contains(&g.b) && model.hard[g.a]));
    let pulled: Vec<usize> = pulls.iter().map(|p| p.0).collect();
    let others: Vec<usize> = comp.iter().copied().filter(|i| !pulled.contains(i)).collect();

    // How far the pulls are from done: mm, turns as mm at 10 mm.
    let left = |poses: &[Pose]| -> f64 {
        pulls.iter().map(|(i, p, turning)| if *turning { p.turn_left(&poses[*i]) * 10.0 } else { p.offset(&poses[*i]).length() }).fold(0.0, f64::max)
    };
    let start = poses.to_vec();
    let mut now = left(poses);
    let mut too_fast = false;
    let mut reach = 1.0;
    for _ in 0..STEPS {
        if now < THERE {
            return false;
        }
        // The pulls of this step: a part of the way.
        let steps = |(i, p, turning): &(usize, Pull, bool)| {
            let turn = if *turning || !held { p.turn_left(&poses[*i]) / STEP_RAD } else { 0.0 };
            turn.max(p.offset(&poses[*i]).length() / STEP_MM)
        };
        let part = (reach / pulls.iter().map(steps).fold(1.0, f64::max)).min(1.0);
        let step: Vec<(usize, Pull, bool)> = pulls
            .iter()
            .map(|&(i, p, turning)| {
                let at = poses[i].t + poses[i].q * p.grab;
                (i, Pull { to: at.lerp(p.to, part), turn: poses[i].q.slerp(p.turn, part).normalize(), ..p }, turning)
            })
            .collect();
        let mut best: Option<(f64, Vec<Pose>)> = None;
        let mut consider = |best: &mut Option<(f64, Vec<Pose>)>, mut trial: Vec<Pose>, movers: &[usize], buf: &mut Vec<f64>| {
            lm_solve(&prob, &blocks, &mut trial, movers, ITERS);
            let leaps = held && comp.iter().any(|&i| trial[i].q.angle_between(start[i].q) > LEAP_RAD);
            too_fast |= leaps;
            if !leaps && prob.misfit(&blocks, &trial, buf) <= allowed && trial.iter().all(Pose::is_finite) {
                let l = left(&trial);
                if best.as_ref().is_none_or(|b| l < b.0) {
                    *best = Some((l, trial));
                }
            }
        };
        let goal = now * (1.0 - part);
        if !held {
            // Nothing holds these parts in place: the pulled one goes there, the others follow.
            let mut trial = poses.to_vec();
            for (i, p, _) in &step {
                trial[*i] = Pose { t: p.to - p.turn * p.grab, q: p.turn };
            }
            consider(&mut best, trial, &others, &mut buf);
        }
        // First without turning what is only pulled (a part on a plane slides, it does not
        // spin); when that does not lead there, the pull may turn it (a part on a hinge).
        for free in [false, true] {
            if best.as_ref().is_some_and(|b| b.0 <= goal + THERE) {
                break;
            }
            let mut wishes = blocks.clone();
            wishes.extend(step.iter().map(|&(i, p, turning)| {
                let pull = match (turning, free) {
                    (true, false) => Pull { rot: 0.2, ..p },
                    // About a hinge somewhere else.
                    (true, true) => Pull { pos: 4e-5, rot: 0.2, ..p },
                    (false, false) => Pull { turn: poses[i].q, rot: 0.2, ..p },
                    (false, true) => Pull { turn: poses[i].q, rot: 0.001, ..p },
                };
                Block::Pull(i, pull)
            }));
            let mut trial = poses.to_vec();
            lm_solve(&prob, &wishes, &mut trial, comp, ITERS);
            consider(&mut best, trial, comp, &mut buf);
        }
        match best {
            Some((l, trial)) if l < now - 1e-6 * now.max(1.0) => {
                let way = pulls.iter().map(|(i, p, _)| (trial[*i].t + trial[*i].q * p.grab - poses[*i].t - poses[*i].q * p.grab).length()).fold(0.0, f64::max);
                poses.copy_from_slice(&trial);
                now = l;
                // It hardly moves although the pull is far: that may be all of it, so look further.
                reach = if way < 0.3 * STEP_MM { reach * 4.0 } else { (reach * 2.0).min(1.0) };
            }
            // As near as it gets.
            Some((l, _)) if l < now + 1e-4 * now && part >= 1.0 => return false,
            Some((l, _)) if l < now + 1e-4 * now && reach >= 1.0 => reach *= 16.0,
            _ if reach > 0.05 => reach = reach.min(1.0) * 0.25,
            _ => return too_fast && now < left(&start) * (1.0 - 1e-6),
        }
    }
    now >= THERE
}
