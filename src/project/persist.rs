//! Per-tab persistence: loading merged state into the ECS, streaming preview
//! textures, writing local edits to the operation journal, and autosaving.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use bevy::prelude::*;
use bevy::tasks::{AsyncComputeTaskPool, Task, futures::check_ready};

use crate::canvas::camera::View;
use crate::canvas::frames;
use crate::canvas::lod::{FrameCounter, GpuTextureState};
use crate::canvas::manipulate::ZCounter;
use crate::canvas::node::{
    CanvasNode, ImageData, ImageNode, NodeKind, Pose, TabOwner, to_bevy_image,
};
use uuid::Uuid;

use super::import::{read_preview_cache, write_preview_cache};
use super::local;
use super::oplog::{self, Clock, Journal, MergeState, NodeId, Op, SavedNode};
use super::store::ProjectStore;
use super::tabs::Tabs;

/// Per-project save bookkeeping (last-known state of every node).
#[derive(Default)]
pub struct PersistenceState {
    pub saved: HashMap<NodeId, SavedNode>,
    pub seconds_since_save: f32,
}

#[derive(Resource, Default)]
pub struct PreviewLoader {
    queues: HashMap<u64, VecDeque<PreviewJob>>,
    in_flight: Vec<(PreviewJob, Task<Regen>)>,
    /// Failed decodes whose source file has not arrived yet. Delayed so a
    /// missing file does not spin every frame.
    retry: Vec<(Instant, PreviewJob)>,
    active: Option<u64>,
}

impl PreviewLoader {
    /// True while previews are still queued or regenerating. The idle throttle
    /// keeps the loop at full speed until this drains.
    pub fn is_active(&self) -> bool {
        !self.in_flight.is_empty()
            || self
                .active
                .and_then(|id| self.queues.get(&id))
                .is_some_and(|q| !q.is_empty())
    }

    pub fn activate(&mut self, tab_id: u64) {
        if self.active == Some(tab_id) {
            return;
        }
        if let Some(previous) = self.active {
            let queue = self.queues.entry(previous).or_default();
            // Dropping tasks cancels queued work; a running decode may finish once.
            for (job, _task) in self.in_flight.drain(..) {
                queue.push_front(job);
            }
        }
        self.active = Some(tab_id);
    }

    pub fn forget(&mut self, tab_id: u64) {
        self.queues.remove(&tab_id);
        self.retry.retain(|(_, job)| job.tab_id != tab_id);
        if self.active == Some(tab_id) {
            self.in_flight.clear();
            self.active = None;
        }
    }

    pub fn enqueue(
        &mut self,
        tab_id: u64,
        entity: Entity,
        image_path: PathBuf,
        cache_dir: PathBuf,
        hash: String,
    ) {
        self.queues
            .entry(tab_id)
            .or_default()
            .push_back(PreviewJob {
                entity,
                tab_id,
                image_path,
                cache_dir,
                hash,
                attempts: 0,
            });
    }
}

#[derive(Clone)]
struct PreviewJob {
    entity: Entity,
    tab_id: u64,
    image_path: PathBuf,
    cache_dir: PathBuf,
    hash: String,
    attempts: u32,
}

struct Regen {
    entity: Entity,
    tab_id: u64,
    image_path: PathBuf,
    cache_dir: PathBuf,
    hash: String,
    attempts: u32,
    image: Option<Image>,
    size: UVec2,
}

const AUTOSAVE_INTERVAL: f32 = 1.5;
/// Cap on preview decodes in flight at once.
const MAX_PREVIEW_IN_FLIGHT: usize = 32;
/// Preview longest edge, pixels. The regenerator here and the pre-load size
/// guess in `node.rs` must both match `import::PREVIEW_MAX`.
pub const PREVIEW_MAX: u32 = 512;
/// Retry delay for a preview whose source file has not arrived yet.
const PREVIEW_RETRY_MIN: u64 = 2;
const PREVIEW_RETRY_MAX: u64 = 30;

/// Solid dark-gray texture bound to restored nodes whose preview hasn't loaded
/// yet: the node reads as a dim card instead of an invisible sprite.
pub(crate) fn pending_placeholder() -> Image {
    to_bevy_image(image::DynamicImage::ImageRgba8(
        image::RgbaImage::from_pixel(1, 1, image::Rgba([0x33, 0x33, 0x33, 0xFF])),
    ))
}

/// Load a project's merged nodes into the world (hidden when `visible` is
/// false). Returns the number of nodes spawned.
#[allow(clippy::too_many_arguments)]
pub fn load_into_world(
    store: &ProjectStore,
    merge: &MergeState,
    tab_id: u64,
    visible: bool,
    commands: &mut Commands,
    images: &mut Assets<Image>,
    zc: &mut ZCounter,
    loader: &mut PreviewLoader,
    state: &mut PersistenceState,
) -> anyhow::Result<usize> {
    let placeholder = images.add(pending_placeholder());
    let mut count = 0usize;
    let mut missing = 0usize;

    for (id, saved) in merge.visible_nodes() {
        let saved = normalize_saved(saved.clone());
        spawn_saved_node(
            commands,
            tab_id,
            id,
            &saved,
            visible,
            store,
            &placeholder,
            loader,
            zc,
        );
        if saved.kind == "image" {
            let abs_path = saved
                .src
                .as_ref()
                .map(|src| store.root.join(src))
                .unwrap_or_default();
            if !abs_path.exists() {
                missing += 1;
                if missing <= 5 {
                    warn!("image file missing: {}", abs_path.display());
                }
            }
        }
        state.saved.insert(id, saved);
        count += 1;
    }

    if missing > 0 {
        warn!(
            "{missing} image file(s) missing under {}",
            store.root.display()
        );
    }

    Ok(count)
}

/// Spawn one node from stored state and queue its preview if needed.
#[allow(clippy::too_many_arguments)]
pub fn spawn_saved_node(
    commands: &mut Commands,
    tab_id: u64,
    id: NodeId,
    saved: &SavedNode,
    visible: bool,
    store: &ProjectStore,
    placeholder: &Handle<Image>,
    loader: &mut PreviewLoader,
    zc: &mut ZCounter,
) -> Option<Entity> {
    zc.0 = zc.0.max(saved.z);
    if saved.kind == "frame" {
        return Some(frames::spawn_frame(
            commands,
            tab_id,
            visible,
            Some(id),
            saved.label.clone().unwrap_or_else(|| "Frame".to_string()),
            Pose {
                center: Vec2::new(saved.x, saved.y),
                size: Vec2::new(saved.w, saved.h),
                rot: saved.rot,
            },
            saved.z,
            saved.link.clone(),
        ));
    }
    if saved.kind == "text" {
        return Some(crate::canvas::text::spawn_text(
            commands,
            tab_id,
            visible,
            Some(id),
            saved.label.clone().unwrap_or_else(|| "Label".to_string()),
            crate::canvas::palette::clamp_index(saved.color.unwrap_or(15)),
            Pose {
                center: Vec2::new(saved.x, saved.y),
                size: Vec2::new(saved.w.max(8.0), saved.h.max(8.0)),
                rot: saved.rot,
            },
            saved.z,
            saved.link.clone(),
            true,
            card_from_saved(saved),
            note_from_saved(saved),
        ));
    }
    if saved.kind == "stroke" {
        let Some(stored) = saved.strokes.first() else {
            return None;
        };
        let space = saved
            .stroke_space
            .map(|s| Vec2::new(s[0].max(1e-3), s[1].max(1e-3)))
            .unwrap_or_else(|| Vec2::new(saved.w.max(1.0), saved.h.max(1.0)));
        return Some(crate::canvas::ink::spawn_stroke_node(
            commands,
            tab_id,
            visible,
            Some(id),
            crate::canvas::node::StrokeNode {
                points: stored.pts.iter().map(|p| Vec2::new(p[0], p[1])).collect(),
                width: stored.width.max(0.05),
                color: crate::canvas::palette::clamp_index(stored.color),
                space,
            },
            Pose {
                center: Vec2::new(saved.x, saved.y),
                size: Vec2::new(saved.w.max(1.0), saved.h.max(1.0)),
                rot: saved.rot,
            },
            saved.z,
            saved.link.clone(),
        ));
    }
    if saved.kind != "image" {
        return None;
    }
    let rel_path = saved.src.clone()?;
    let natural = UVec2::new(
        saved.img_w.unwrap_or(1).max(1) as u32,
        saved.img_h.unwrap_or(1).max(1) as u32,
    );
    let hash = saved.hash.clone().unwrap_or_default();
    let abs_path = store.root.join(&rel_path);
    let has_crop = matches!(
        (saved.crop_w, saved.crop_h),
        (Some(w), Some(h)) if w > 0.0 && h > 0.0
    );
    let crop = if has_crop {
        Rect::from_corners(
            Vec2::new(saved.crop_x.unwrap_or(0.0), saved.crop_y.unwrap_or(0.0)),
            Vec2::new(
                saved.crop_x.unwrap_or(0.0) + saved.crop_w.unwrap_or(0.0),
                saved.crop_y.unwrap_or(0.0) + saved.crop_h.unwrap_or(0.0),
            ),
        )
    } else {
        ImageData::full_crop(natural)
    };
    let px_scale = saved.px_scale.filter(|p| *p > 0.0).unwrap_or_else(|| {
        let nat = natural.as_vec2().max(Vec2::ONE);
        (saved.w / nat.x).max(saved.h / nat.y).max(1e-4)
    });
    let size = crop.size() * px_scale;
    let pose = Pose {
        center: Vec2::new(saved.x, saved.y),
        size,
        rot: saved.rot,
    };
    let preview_size = ImageData::preview_size_for(natural);
    let data = ImageData {
        rel_path,
        abs_path: abs_path.clone(),
        orig_name: saved.orig_name.clone().unwrap_or_default(),
        hash: hash.clone(),
        natural,
        preview: placeholder.clone(),
        preview_size,
        preview_pending: true,
        crop,
        px_scale,
        source_url: saved.source_url.clone(),
        strokes: saved
            .strokes
            .iter()
            .map(|stroke| crate::canvas::node::ImageStroke {
                points: stroke.pts.iter().map(|p| Vec2::new(p[0], p[1])).collect(),
                width: stroke.width,
                color: stroke.color,
            })
            .collect(),
        strokes_hidden: saved.strokes_hidden,
        key: saved.image_key,
    };

    let entity = commands
        .spawn((
            CanvasNode {
                node_id: Some(id),
                kind: NodeKind::Image(ImageNode {
                    data,
                    full: None,
                    full_incoming: None,
                    sampler_nearest: false,
                    pending_cpu_free: None,
                    resident_bytes: 0,
                    last_needed: 0.0,
                    sprite_material: None,
                }),
                size: pose.size,
                rotation: pose.rot,
                link: saved.link.clone(),
            },
            Sprite {
                image: placeholder.clone(),
                custom_size: Some(pose.size),
                rect: Some(ImageData::tier_rect_of(crop, natural, preview_size, false)),
                flip_x: saved.flip_x,
                flip_y: saved.flip_y,
                ..default()
            },
            Transform {
                translation: Vec3::new(pose.center.x, pose.center.y, saved.z),
                rotation: Quat::from_rotation_z(pose.rot),
                ..default()
            },
            TabOwner(tab_id),
            if visible {
                Visibility::Inherited
            } else {
                Visibility::Hidden
            },
        ))
        .id();

    if !visible {
        commands
            .entity(entity)
            .insert(crate::canvas::node::InactiveTab);
    }
    loader.enqueue(tab_id, entity, abs_path, store.cache_dir(), hash);
    Some(entity)
}

/// Save all nodes belonging to `tab_id` (insert / update / delete) as one
/// journal batch, then update the merge state and local bookkeeping.
pub fn save_nodes(
    tab_id: u64,
    journal: &mut Journal,
    merge: &mut MergeState,
    state: &mut PersistenceState,
    clock: &mut Clock,
    q: &mut Query<(Entity, &Transform, &mut CanvasNode, &Sprite, &TabOwner)>,
) -> bool {
    let t0 = Instant::now();

    let mut inserts: Vec<(Entity, NodeId, SavedNode)> = Vec::new();
    let mut updates: Vec<(NodeId, SavedNode)> = Vec::new();
    let mut current: HashSet<NodeId> = HashSet::new();

    for (e, tf, node, sprite, owner) in q.iter_mut() {
        if owner.0 != tab_id {
            continue;
        }
        let saved = saved_from(tf, &node, sprite);
        match node.node_id {
            None => {
                let id = Uuid::now_v7();
                current.insert(id);
                inserts.push((e, id, saved));
            }
            Some(id) => {
                current.insert(id);
                if state.saved.get(&id) != Some(&saved) {
                    updates.push((id, saved));
                }
            }
        }
    }

    let gone: Vec<NodeId> = state
        .saved
        .keys()
        .filter(|id| !current.contains(id))
        .copied()
        .collect();

    if inserts.is_empty() && updates.is_empty() && gone.is_empty() {
        return false;
    }

    let mut ops: Vec<Op> = Vec::with_capacity(inserts.len() + updates.len() + gone.len());
    for (_, id, node) in &inserts {
        ops.push(Op {
            id: *id,
            rev: clock.tick(),
            deleted: false,
            node: Some(node.clone()),
        });
    }
    for (id, node) in &updates {
        ops.push(Op {
            id: *id,
            rev: clock.tick(),
            deleted: false,
            node: Some(node.clone()),
        });
    }
    for id in &gone {
        ops.push(Op {
            id: *id,
            rev: clock.tick(),
            deleted: true,
            node: None,
        });
    }

    if let Err(err) = journal.append(ops.clone()) {
        warn!("journal append failed: {err:#}");
        return false;
    }
    local::save_clock(clock);
    for op in &ops {
        merge.merge(op.id, op.rev.clone(), op.deleted, op.node.clone());
    }

    for (e, id, saved) in inserts {
        if let Ok((_, _, mut node, _, _)) = q.get_mut(e) {
            node.node_id = Some(id);
        }
        state.saved.insert(id, saved);
    }
    for (id, saved) in updates {
        state.saved.insert(id, saved);
    }
    for id in gone {
        state.saved.remove(&id);
    }

    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    if ms > 40.0 {
        debug!("save diag: {ms:.1} ms (slow save!)");
    }
    true
}

pub(crate) fn card_from_saved(saved: &SavedNode) -> Option<crate::canvas::node::Card> {
    let stored = saved.card.as_ref()?;
    let key = uuid::Uuid::parse_str(&stored.key).ok()?;
    let mut edges: Vec<uuid::Uuid> = stored
        .edges
        .iter()
        .filter_map(|edge| uuid::Uuid::parse_str(edge).ok())
        .filter(|edge| *edge != key)
        .collect();
    edges.sort();
    edges.dedup();
    Some(crate::canvas::node::Card { key, edges })
}

pub(crate) fn note_from_saved(saved: &SavedNode) -> crate::canvas::node::NoteInfo {
    let mut about = saved.about.clone();
    about.sort();
    about.dedup();
    crate::canvas::node::NoteInfo {
        about,
        wrap: saved.wrap,
        scale: 0.0,
    }
}

pub(crate) fn card_to_saved(card: &crate::canvas::node::Card) -> crate::project::oplog::SavedCard {
    let mut edges: Vec<String> = card.edges.iter().map(|edge| edge.to_string()).collect();
    edges.sort();
    edges.dedup();
    crate::project::oplog::SavedCard {
        key: card.key.to_string(),
        edges,
    }
}

/// Fill in defaults that the scene derives on spawn, so the saved baseline
/// matches what the ECS will report on the next diff. Missing crop/scale fields
/// come from older rows and must not look like a local edit.
pub(crate) fn normalize_saved(mut saved: SavedNode) -> SavedNode {
    if saved.kind == "frame" {
        if saved.label.is_none() {
            saved.label = Some("Frame".to_string());
        }
        return saved;
    }
    if saved.kind == "text" {
        if saved.label.as_deref().unwrap_or("").is_empty() {
            saved.label = Some("Label".to_string());
        }
        saved.color = Some(crate::canvas::palette::clamp_index(
            saved.color.unwrap_or(15),
        ));
        saved.about.sort();
        saved.about.dedup();
        if let Some(card) = saved.card.as_mut() {
            card.edges.sort();
            card.edges.dedup();
            card.edges.retain(|edge| edge != &card.key && uuid::Uuid::parse_str(edge).is_ok());
            if uuid::Uuid::parse_str(&card.key).is_err() {
                saved.card = None;
            }
        }
        return saved;
    }
    if saved.kind == "stroke" {
        if saved.stroke_space.is_none() {
            saved.stroke_space = Some([saved.w.max(1.0), saved.h.max(1.0)]);
        }
        return saved;
    }
    if saved.kind != "image" {
        return saved;
    }
    let natural = Vec2::new(
        saved.img_w.unwrap_or(1).max(1) as f32,
        saved.img_h.unwrap_or(1).max(1) as f32,
    );
    if !matches!(
        (saved.crop_w, saved.crop_h),
        (Some(w), Some(h)) if w > 0.0 && h > 0.0
    ) {
        saved.crop_x = Some(0.0);
        saved.crop_y = Some(0.0);
        saved.crop_w = Some(natural.x);
        saved.crop_h = Some(natural.y);
    }
    if !saved.px_scale.is_some_and(|scale| scale > 0.0) {
        let natural = natural.max(Vec2::ONE);
        saved.px_scale = Some((saved.w / natural.x).max(saved.h / natural.y).max(1e-4));
    }
    if saved.orig_name.is_none() {
        saved.orig_name = Some(String::new());
    }
    if saved.hash.is_none() {
        saved.hash = Some(String::new());
    }
    saved
}

pub(crate) fn saved_from(tf: &Transform, node: &CanvasNode, sprite: &Sprite) -> SavedNode {
    use crate::project::oplog::SavedStroke;

    let mut saved = SavedNode {
        x: tf.translation.x,
        y: tf.translation.y,
        w: node.size.x,
        h: node.size.y,
        rot: node.rotation,
        z: tf.translation.z,
        flip_x: sprite.flip_x,
        flip_y: sprite.flip_y,
        link: node.link.clone(),
        ..Default::default()
    };
    match &node.kind {
        NodeKind::Image(img) => {
            saved.kind = "image".to_string();
            saved.src = Some(img.data.rel_path.clone());
            saved.orig_name = Some(img.data.orig_name.clone());
            saved.hash = Some(img.data.hash.clone());
            saved.img_w = Some(img.data.natural.x as i64);
            saved.img_h = Some(img.data.natural.y as i64);
            saved.crop_x = Some(img.data.crop.min.x);
            saved.crop_y = Some(img.data.crop.min.y);
            saved.crop_w = Some(img.data.crop.width());
            saved.crop_h = Some(img.data.crop.height());
            saved.px_scale = Some(img.data.px_scale);
            saved.source_url = img.data.source_url.clone();
            saved.strokes_hidden = img.data.strokes_hidden;
            saved.image_key = img.data.key;
            saved.strokes = img
                .data
                .strokes
                .iter()
                .map(|stroke| SavedStroke {
                    pts: stroke.points.iter().map(|p| [p.x, p.y]).collect(),
                    color: stroke.color,
                    width: stroke.width,
                })
                .collect();
        }
        NodeKind::Frame(frame) => {
            saved.kind = "frame".to_string();
            saved.label = Some(frame.label.clone());
        }
        NodeKind::Text(text) => {
            saved.kind = "text".to_string();
            saved.label = Some(text.body.clone());
            saved.color = Some(text.color);
            saved.card = text.card.as_ref().map(card_to_saved);
            saved.about = text.note.about.clone();
            saved.wrap = text.note.wrap;
        }
        NodeKind::Stroke(stroke) => {
            saved.kind = "stroke".to_string();
            saved.color = Some(stroke.color);
            saved.stroke_space = Some([stroke.space.x, stroke.space.y]);
            saved.strokes = vec![SavedStroke {
                pts: stroke.points.iter().map(|p| [p.x, p.y]).collect(),
                color: stroke.color,
                width: stroke.width,
            }];
        }
    }
    saved
}

/// Periodic autosave of the active tab plus a throttled local camera write.
///
/// Real time, not the default clock: that one counts at most 0.25 s per frame,
/// so at the idle heartbeat an edit would wait several times the interval.
pub fn autosave(
    time: Res<Time<Real>>,
    mut tabs: ResMut<Tabs>,
    view: Res<View>,
    mut q: Query<(Entity, &Transform, &mut CanvasNode, &Sprite, &TabOwner)>,
) {
    if tabs.stored.is_empty() {
        return;
    }
    let active = tabs.active.min(tabs.stored.len() - 1);
    let tabs = &mut *tabs;
    let clock = &mut tabs.clock;
    let tab = &mut tabs.stored[active];
    if !tab.loaded {
        return;
    }
    tab.state.seconds_since_save += time.delta_secs();
    if tab.state.seconds_since_save < AUTOSAVE_INTERVAL {
        return;
    }
    tab.state.seconds_since_save = 0.0;
    tab.view = (view.center, view.log_scale);

    if save_nodes(
        tab.id,
        &mut tab.journal,
        &mut tab.merge,
        &mut tab.state,
        clock,
        &mut q,
    ) {
        tab.state_dirty = true;
        tab.checkpoint_dirty = true;
    }
    local::save_view(&tab.store.root, view.center, view.log_scale);
}

/// Stream preview textures in. Decoding runs on the async compute pool so a big
/// project loads across every core; the main thread only uploads finished
/// images and binds them.
pub fn pump_preview_loads(
    mut loader: ResMut<PreviewLoader>,
    mut images: ResMut<Assets<Image>>,
    mut tex_state: ResMut<GpuTextureState>,
    frame: Res<FrameCounter>,
    mut q: Query<(&mut CanvasNode, &mut Sprite), Without<crate::canvas::node::InactiveTab>>,
) {
    // Move due retries back into the queue.
    let now = Instant::now();
    let mut i = 0;
    while i < loader.retry.len() {
        if loader.retry[i].0 <= now {
            let (_, job) = loader.retry.swap_remove(i);
            if let Some(queue) = loader.queues.get_mut(&job.tab_id) {
                queue.push_front(job);
            }
        } else {
            i += 1;
        }
    }

    // Completed decodes.
    let mut i = 0;
    while i < loader.in_flight.len() {
        if let Some(regen) = check_ready(&mut loader.in_flight[i].1) {
            let _ = loader.in_flight.swap_remove(i);
            match regen.image {
                Some(image) => {
                    if let Ok((mut node, mut sprite)) = q.get_mut(regen.entity) {
                        let handle = images.add(image);
                        tex_state.touch(handle.id(), frame.0);
                        if let Some(img) = node.image_mut() {
                            img.data.preview = handle.clone();
                            img.data.preview_size = regen.size;
                            img.data.preview_pending = false;
                        }
                        let showing_full = node.image().map(|i| i.full.is_some()).unwrap_or(false);
                        if !showing_full {
                            sprite.image = handle;
                            if let Some(img) = node.image() {
                                sprite.rect = Some(img.active_rect());
                            }
                        }
                    }
                }
                None => {
                    // A missing source file usually means the blob is still on
                    // its way from another machine. Retry with a backoff. A
                    // file that exists but cannot be decoded may also be a
                    // partially replicated version, so give it a few attempts
                    // before treating it as permanently bad.
                    let exists = regen.image_path.exists();
                    let give_up = exists && regen.attempts >= 4;
                    if give_up {
                        if let Ok((mut node, _)) = q.get_mut(regen.entity)
                            && let Some(img) = node.image_mut()
                        {
                            img.data.preview_pending = false;
                        }
                        warn!(
                            "preview for {} not generated (file unreadable)",
                            regen.image_path.display()
                        );
                    } else {
                        let attempts = regen.attempts.saturating_add(1);
                        let delay = PREVIEW_RETRY_MIN
                            .saturating_mul(1u64 << attempts.min(4))
                            .min(PREVIEW_RETRY_MAX);
                        loader.retry.push((
                            Instant::now() + Duration::from_secs(delay),
                            PreviewJob {
                                entity: regen.entity,
                                tab_id: regen.tab_id,
                                image_path: regen.image_path,
                                cache_dir: regen.cache_dir,
                                hash: regen.hash,
                                attempts,
                            },
                        ));
                    }
                }
            }
        } else {
            i += 1;
        }
    }

    let Some(active) = loader.active else {
        return;
    };
    while loader.in_flight.len() < MAX_PREVIEW_IN_FLIGHT {
        let Some(job) = loader.queues.get_mut(&active).and_then(VecDeque::pop_front) else {
            break;
        };
        if q.get_mut(job.entity).is_err() {
            continue;
        }
        let PreviewJob {
            entity,
            tab_id,
            image_path,
            cache_dir,
            hash,
            attempts,
        } = job.clone();
        let task = AsyncComputeTaskPool::get().spawn(async move {
            let image_path_for_result = image_path.clone();
            let cache_dir_for_result = cache_dir.clone();
            let hash_for_result = hash.clone();
            if let Some(cached) = read_preview_cache(&cache_dir, &hash) {
                let size = UVec2::new(cached.width().max(1), cached.height().max(1));
                return Regen {
                    entity,
                    tab_id,
                    image_path: image_path_for_result,
                    cache_dir: cache_dir_for_result,
                    hash: hash_for_result,
                    attempts,
                    image: Some(to_bevy_image(cached)),
                    size,
                };
            }
            let loaded = std::fs::read(&image_path)
                .map_err(|err| format!("read failed: {err}"))
                .and_then(|bytes| {
                    image::load_from_memory(&bytes).map_err(|err| format!("decode failed: {err}"))
                });
            match loaded {
                Ok(dyn_img) => {
                    let preview = dyn_img.resize(
                        PREVIEW_MAX,
                        PREVIEW_MAX,
                        image::imageops::FilterType::CatmullRom,
                    );
                    let size = UVec2::new(preview.width().max(1), preview.height().max(1));
                    write_preview_cache(&cache_dir, &hash, &preview);
                    Regen {
                        entity,
                        tab_id,
                        image_path: image_path_for_result,
                        cache_dir: cache_dir_for_result,
                        hash: hash_for_result,
                        attempts,
                        image: Some(to_bevy_image(preview)),
                        size,
                    }
                }
                Err(err) => {
                    warn!(
                        "preview for {hash} not regenerated ({err}): {}",
                        image_path.display()
                    );
                    Regen {
                        entity,
                        tab_id,
                        image_path: image_path_for_result,
                        cache_dir: cache_dir_for_result,
                        hash: hash_for_result,
                        attempts,
                        image: None,
                        size: UVec2::ONE,
                    }
                }
            }
        });
        loader.in_flight.push((job, task));
    }
}

/// Persist local merged state and a checkpoint for this device on exit.
pub fn save_on_exit(tab: &super::tabs::OpenTab, device: &str) {
    local::save_state(&tab.store.root, &tab.merge, &tab.files);
    local::save_view(&tab.store.root, tab.view.0, tab.view.1);
    if let Err(err) = oplog::write_checkpoint(&tab.store.checkpoint_dir(), device, &tab.merge) {
        warn!("checkpoint write failed: {err:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(index: u32) -> PreviewJob {
        PreviewJob {
            entity: Entity::from_raw_u32(index).unwrap(),
            tab_id: index as u64,
            image_path: PathBuf::new(),
            cache_dir: PathBuf::new(),
            hash: index.to_string(),
            attempts: 0,
        }
    }

    #[test]
    fn inactive_previews_do_not_keep_the_app_busy() {
        let mut loader = PreviewLoader::default();
        loader.queues.entry(1).or_default().push_back(job(1));
        loader.activate(0);
        assert!(!loader.is_active());
        loader.activate(1);
        assert!(loader.is_active());
        loader.activate(0);
        assert!(!loader.is_active());
        assert_eq!(loader.queues[&1].len(), 1);
        loader.forget(1);
        assert!(!loader.queues.contains_key(&1));
    }

    #[test]
    fn card_fields_survive_normalize_and_plain_text_stays_plain() {
        let key = uuid::Uuid::now_v7();
        let other = uuid::Uuid::now_v7();
        let saved = normalize_saved(SavedNode {
            kind: "text".into(),
            w: 180.0,
            h: 48.0,
            label: Some("Drain faster".into()),
            card: Some(crate::project::oplog::SavedCard {
                key: key.to_string(),
                edges: vec![other.to_string(), other.to_string(), key.to_string()],
            }),
            ..Default::default()
        });
        let card = card_from_saved(&saved).expect("card");
        assert_eq!(card.key, key);
        assert_eq!(card.edges, vec![other]);

        let plain = normalize_saved(SavedNode {
            kind: "text".into(),
            label: Some("Label".into()),
            ..Default::default()
        });
        assert!(plain.card.is_none());
        assert!(card_from_saved(&plain).is_none());
    }

    #[test]
    fn switching_requeues_in_flight_previews_without_uploading_them() {
        let pool = bevy::tasks::TaskPoolBuilder::new().num_threads(1).build();
        let mut loader = PreviewLoader::default();
        loader.activate(0);
        loader
            .in_flight
            .push((job(1), pool.spawn(std::future::pending::<Regen>())));
        loader.activate(1);
        assert!(loader.in_flight.is_empty());
        assert_eq!(loader.queues[&0].len(), 1);
        assert!(!loader.is_active());
        loader.activate(0);
        assert!(loader.is_active());
        loader.forget(0);
        assert!(!loader.is_active());
    }
}
