//! Context notes: text that says why a set of images is on the board.
//!
//! A note is an ordinary text node whose [`NoteInfo::about`] lists the images
//! it refers to, so it moves, scales, recolors and deletes like any label. The
//! link shows as dotted lines while the note or one of its images is selected,
//! and is written to `context.json` for tools and LLMs (see
//! `project::context_file`).

use std::collections::{HashMap, HashSet};

use bevy::gizmos::config::{GizmoConfigGroup, GizmoLineStyle};
use bevy::prelude::*;
use bevy::window::RequestRedraw;
use bevy_egui::egui;
use uuid::Uuid;

use super::camera::{View, world_per_logical_px};
use super::draw::DrawTool;
use super::graph::line_anchor;
use super::hit::{self, aabb_of};
use super::manipulate::{self, ZCounter, current_pose};
use super::node::{CanvasNode, InactiveTab, NodeSnapshot, NoteInfo, Pose};
use super::selection::{self, NodeQ, Selection};
use super::text::{self, Refits};
use super::undo::{NodeData, NodeRecord, UndoEntry, UndoStack};
use crate::project::tabs::Tabs;
use crate::theme::Accent;

pub const HINT: &str = "What do you like here? Why is it on the board?";

/// Space between a note and the images it describes, in lines of note text.
const GAP_LINES: f32 = 0.6;
/// Smallest glyph scale: about 18 world units next to a 512-unit image.
const MIN_SCALE: f32 = 0.28;
const MAX_SCALE: f32 = 6.0;
/// Notes made while zoomed out are at least this tall on screen (font size,
/// logical px), so the text for a large group reads as its heading.
const MIN_SCREEN_FONT: f32 = 15.0;
const EDITOR_WIDTH: f32 = 320.0;
const EDITOR_SIZE: Vec2 = Vec2::new(340.0, 120.0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoteAction {
    /// Write a new note about the selected images.
    Add,
    /// Attach the selected labels to the selected images.
    Link,
    /// Detach the selected images and/or notes from each other.
    Unlink,
    /// Line the notes of the selected images up around them.
    Arrange,
}

/// The menu, the selection bar and the shortcut all post here;
/// [`run_actions`] picks it up in the same frame.
#[derive(Resource, Default)]
pub struct NoteRequest(pub Option<NoteAction>);

/// A note being written. No node exists until it is committed, so an abandoned
/// draft leaves nothing on the board, in the journal or on the undo stack.
#[derive(Resource, Default)]
pub struct NoteDraft {
    targets: Vec<Entity>,
    text: String,
    /// World position of the editor's top-left corner.
    anchor: Vec2,
    /// Where the editor was last drawn (it is kept inside the window).
    screen: Option<egui::Rect>,
    focus_me: bool,
    had_focus: bool,
}

/// Dotted link lines need their own line style.
#[derive(Default, Reflect, GizmoConfigGroup)]
pub struct NoteLines;

pub struct NotePlugin;

impl Plugin for NotePlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<NoteRequest>()
            .init_resource::<NoteDraft>()
            .init_gizmo_group::<NoteLines>()
            .add_systems(Startup, |mut store: ResMut<GizmoConfigStore>| {
                let (config, _) = store.config_mut::<NoteLines>();
                config.line.width = 2.5;
                config.line.style = GizmoLineStyle::Dotted;
            })
            .add_systems(Update, draw_links.in_set(super::CanvasLateSet));
    }
}

// ---------------------------------------------------------------------------
// What the selection means
// ---------------------------------------------------------------------------

/// The images a note about the current selection would cover: the selected
/// images, plus the images inside any selected frame.
pub fn target_images(q: &NodeQ, selection: &Selection) -> Vec<Entity> {
    let is_image = |e: &Entity| q.get(*e).is_ok_and(|(_, _, _, n)| n.image().is_some());
    let mut out: Vec<Entity> = selection.nodes.iter().copied().filter(is_image).collect();
    let frames: Vec<Pose> = selection
        .nodes
        .iter()
        .filter_map(|e| q.get(*e).ok())
        .filter(|(_, _, _, node)| node.kind.is_frame())
        .map(|(_, tf, _, node)| current_pose(tf, node))
        .collect();
    for e in super::frames::contained_images(&frames, q) {
        if is_image(&e) && !out.contains(&e) {
            out.push(e);
        }
    }
    out
}

/// Which note actions make sense for the selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub images: usize,
    pub link: bool,
    pub unlink: bool,
    pub arrange: bool,
}

pub fn options(q: &NodeQ, selection: &Selection) -> Options {
    let images = target_images(q, selection);
    let keys = keys_of(q, &images);
    // An image that was never saved has no key yet, so nothing is linked to it.
    let all_keyed = keys.len() == images.len();
    let link = !images.is_empty()
        && selected_labels(q, selection)
            .iter()
            .any(|(_, about)| !all_keyed || keys.iter().any(|key| !about.contains(key)));
    let linked = !linked_notes(q, selection, &keys).is_empty();
    Options {
        images: images.len(),
        link,
        unlink: linked,
        arrange: linked,
    }
}

fn keys_of(q: &NodeQ, images: &[Entity]) -> Vec<Uuid> {
    images
        .iter()
        .filter_map(|e| q.get(*e).ok().and_then(|(_, _, _, node)| node.image_key()))
        .collect()
}

/// Keys for `images`, giving one to images that have not been saved yet.
fn ensure_keys(q: &mut NodeQ, images: &[Entity]) -> Vec<Uuid> {
    let mut keys = Vec::with_capacity(images.len());
    for e in images {
        let Ok((_, _, _, mut node)) = q.get_mut(*e) else {
            continue;
        };
        if node.image_key().is_none()
            && let Some(img) = node.image_mut()
        {
            img.data.key = Some(Uuid::now_v7());
        }
        keys.extend(node.image_key());
    }
    keys.sort();
    keys.dedup();
    keys
}

/// Selected plain labels and notes (not skill cards) with what they are about.
fn selected_labels(q: &NodeQ, selection: &Selection) -> Vec<(Entity, Vec<Uuid>)> {
    selection
        .nodes
        .iter()
        .filter_map(|e| {
            let (_, _, _, node) = q.get(*e).ok()?;
            let text = node.kind.text()?;
            text.card.is_none().then(|| (*e, text.note.about.clone()))
        })
        .collect()
}

/// Notes that are selected, or are about one of `keys`.
fn linked_notes(q: &NodeQ, selection: &Selection, keys: &[Uuid]) -> Vec<Entity> {
    q.iter()
        .filter(|(e, _, _, node)| {
            let about = node.about();
            !about.is_empty()
                && (selection.contains(*e) || about.iter().any(|key| keys.contains(key)))
        })
        .map(|(e, ..)| e)
        .collect()
}

/// Notes to carry along when `moving` is dragged: those whose images are all
/// part of the drag. Moving one image out of a group leaves the note behind.
pub fn followers(q: &NodeQ, moving: &[Entity]) -> Vec<Entity> {
    let moving_keys: HashSet<Uuid> = keys_of(q, moving).into_iter().collect();
    if moving_keys.is_empty() {
        return Vec::new();
    }
    let mut live: Option<HashSet<Uuid>> = None;
    let mut out = Vec::new();
    for (e, _, _, node) in q.iter() {
        let about = node.about();
        if moving.contains(&e) || !about.iter().any(|key| moving_keys.contains(key)) {
            continue;
        }
        // Keys of deleted images stay listed (undo can bring them back), but
        // must not pin the note in place.
        let live = live.get_or_insert_with(|| {
            q.iter()
                .filter_map(|(_, _, _, node)| node.image_key())
                .collect()
        });
        if about
            .iter()
            .all(|key| moving_keys.contains(key) || !live.contains(key))
        {
            out.push(e);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Placement
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Above,
    Below,
    Left,
    Right,
}

/// Center for a box of `size` next to `bounds`, clear of every obstacle.
/// A note about a group prefers to sit on top, like a heading; a note about
/// one image prefers to sit below, like a caption. When everything adjacent is
/// taken (an image inside a tight grid) the search moves outward.
fn place(bounds: Rect, size: Vec2, obstacles: &[Rect], gap: f32, group: bool) -> Vec2 {
    let sides = if group {
        [Side::Above, Side::Below, Side::Right, Side::Left]
    } else {
        [Side::Below, Side::Above, Side::Right, Side::Left]
    };
    let half = size * 0.5;
    let spot = |side: Side, along: f32, distance: f32| {
        // Start of the edge first: text lines up with the images' left/top.
        let x = (bounds.min.x + half.x).lerp(bounds.max.x - half.x, along);
        let y = (bounds.max.y - half.y).lerp(bounds.min.y + half.y, along);
        match side {
            Side::Above => Vec2::new(x, bounds.max.y + distance + half.y),
            Side::Below => Vec2::new(x, bounds.min.y - distance - half.y),
            Side::Right => Vec2::new(bounds.max.x + distance + half.x, y),
            Side::Left => Vec2::new(bounds.min.x - distance - half.x, y),
        }
    };
    let mut distance = gap;
    for _ in 0..28 {
        for side in sides {
            for along in [0.0, 0.5, 1.0] {
                let center = spot(side, along, distance);
                let rect = Rect::from_center_size(center, size).inflate(gap * 0.45);
                if !obstacles.iter().any(|o| hit::rects_overlap(*o, rect)) {
                    return center;
                }
            }
        }
        distance += (distance * 0.25).max(gap);
    }
    spot(sides[0], 0.0, gap)
}

/// Boxes a note must not cover. Frames are containers, so they don't count.
fn obstacles(q: &NodeQ, except: &[Entity]) -> Vec<Rect> {
    q.iter()
        .filter(|(e, _, _, node)| !node.kind.is_frame() && !except.contains(e))
        .map(|(_, tf, _, node)| aabb_of(&current_pose(tf, node)))
        .collect()
}

/// Bounds of the live images in `about`, and how many there are.
fn bounds_of(q: &NodeQ, about: &[Uuid]) -> Option<(Rect, usize)> {
    let poses: Vec<Pose> = q
        .iter()
        .filter(|(_, _, _, node)| node.image_key().is_some_and(|key| about.contains(&key)))
        .map(|(_, tf, _, node)| current_pose(tf, node))
        .collect();
    manipulate::union_aabb(&poses).map(|rect| (rect, poses.len()))
}

fn gap_for(scale: f32) -> f32 {
    text::REF_FONT_PX * scale * GAP_LINES
}

/// Rough box of a note before its real layout is known.
fn estimated_size(body: &str, scale: f32) -> Vec2 {
    let char_px = text::REF_FONT_PX * 0.5;
    let per_line = (text::NOTE_WRAP_PX / char_px).floor();
    let mut lines = 0.0f32;
    let mut widest = 1.0f32;
    for line in body.split('\n') {
        let chars = line.chars().count() as f32;
        lines += (chars / per_line).ceil().max(1.0);
        widest = widest.max(chars.min(per_line));
    }
    Vec2::new(widest * char_px, lines * text::REF_FONT_PX * 1.3) * scale
}

/// Where the center goes when a note's box changes from `old` to `new` size
/// after an edit: the side facing the images stays put, so a growing text never
/// runs over them.
fn regrow(center: Vec2, old: Vec2, new: Vec2, images: Option<Rect>) -> Vec2 {
    let grow = (new - old) * 0.5;
    let above = images.is_some_and(|r| center.y - old.y * 0.5 >= r.max.y);
    let left = images.is_some_and(|r| center.x + old.x * 0.5 <= r.min.x);
    center
        + Vec2::new(
            if left { -grow.x } else { grow.x },
            if above { grow.y } else { -grow.y },
        )
}

/// Finish what `text::sync_labels` measured: put a new note next to its
/// images, and keep an edited one clear of them.
pub fn settle(mut refits: ResMut<Refits>, mut undo: ResMut<UndoStack>, mut q: NodeQ) {
    for refit in std::mem::take(&mut refits.0) {
        let Ok((_, tf, _, node)) = q.get(refit.entity) else {
            continue;
        };
        let center = tf.translation.truncate();
        let scale = node.kind.text().map_or(MIN_SCALE, |text| text.note.scale);
        let images = bounds_of(&q, node.about());
        let next = match images {
            Some((bounds, count)) if refit.first => place(
                bounds,
                refit.new,
                &obstacles(&q, &[refit.entity]),
                gap_for(scale),
                count > 1,
            ),
            _ => regrow(center, refit.old, refit.new, images.map(|(rect, _)| rect)),
        };
        if let Ok((_, mut tf, _, _)) = q.get_mut(refit.entity) {
            tf.translation.x = next.x;
            tf.translation.y = next.y;
        }
        if refit.first {
            // Redo should bring the note back where it ended up.
            for entry in undo.past.iter_mut().rev() {
                if let UndoEntry::Added { items } = entry
                    && let Some(item) = items.iter_mut().find(|i| i.entity == refit.entity)
                {
                    item.snap.pose.center = next;
                    break;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn run_actions(
    mut request: ResMut<NoteRequest>,
    mut draft: ResMut<NoteDraft>,
    mut undo: ResMut<UndoStack>,
    mut redraw: MessageWriter<RequestRedraw>,
    selection: Res<Selection>,
    view: Res<View>,
    mut q: NodeQ,
) {
    let Some(action) = request.0.take() else {
        return;
    };
    let images = target_images(&q, &selection);
    match action {
        NoteAction::Add => {
            let poses: Vec<Pose> = images
                .iter()
                .filter_map(|e| q.get(*e).ok())
                .map(|(_, tf, _, node)| current_pose(tf, node))
                .collect();
            let Some(bounds) = manipulate::union_aabb(&poses) else {
                return;
            };
            let wpp = view.scale() as f32;
            let size = EDITOR_SIZE * wpp;
            let center = place(
                bounds,
                size,
                &obstacles(&q, &[]),
                12.0 * wpp,
                images.len() > 1,
            );
            *draft = NoteDraft {
                targets: images,
                anchor: center + Vec2::new(-size.x, size.y) * 0.5,
                focus_me: true,
                ..default()
            };
        }
        NoteAction::Link => {
            let labels = selected_labels(&q, &selection);
            let keys = ensure_keys(&mut q, &images);
            set_about(&mut q, &mut undo, labels, |about| {
                about.extend(keys.iter().copied());
            });
        }
        NoteAction::Unlink => {
            let keys = keys_of(&q, &images);
            let selected = selected_labels(&q, &selection);
            let mut notes: Vec<_> = selected
                .into_iter()
                .filter(|(_, about)| !about.is_empty())
                .collect();
            if notes.is_empty() {
                // Only images: take them out of every note they are in.
                notes = linked_notes(&q, &selection, &keys)
                    .into_iter()
                    .filter_map(|e| Some((e, q.get(e).ok()?.3.about().to_vec())))
                    .collect();
            }
            set_about(&mut q, &mut undo, notes, |about| {
                // Only notes selected: they let go of everything.
                about.retain(|key| !keys.is_empty() && !keys.contains(key));
            });
        }
        NoteAction::Arrange => {
            let keys = keys_of(&q, &images);
            let notes = linked_notes(&q, &selection, &keys);
            arrange(&notes, &mut q, &mut undo);
        }
    }
    redraw.write(RequestRedraw);
}

fn set_about(
    q: &mut NodeQ,
    undo: &mut UndoStack,
    notes: Vec<(Entity, Vec<Uuid>)>,
    edit: impl Fn(&mut Vec<Uuid>),
) {
    let mut items = Vec::new();
    for (entity, before) in notes {
        let mut after = before.clone();
        edit(&mut after);
        after.sort();
        after.dedup();
        if after == before {
            continue;
        }
        if let Ok((_, _, _, mut node)) = q.get_mut(entity)
            && let Some(text) = node.kind.text_mut()
        {
            text.note.about = after.clone();
            items.push((entity, before, after));
        }
    }
    if !items.is_empty() {
        undo.push(UndoEntry::About { items });
    }
}

fn arrange(notes: &[Entity], q: &mut NodeQ, undo: &mut UndoStack) {
    let before = selection::gather_snapshots(q, notes);
    let mut taken = obstacles(q, notes);
    let mut jobs: Vec<(Entity, Rect, usize, NodeSnapshot, f32)> = before
        .iter()
        .filter_map(|(e, snap)| {
            let (_, _, _, node) = q.get(*e).ok()?;
            let (bounds, count) = bounds_of(q, node.about())?;
            let text = node.kind.text()?;
            let lines = text.body.lines().count().max(1) as f32;
            // Line height: exact for paragraphs, derived for linked labels.
            let gap = if text.note.wrap {
                gap_for(text.note.scale)
            } else {
                snap.pose.size.y / lines * GAP_LINES * 0.75
            };
            Some((*e, bounds, count, *snap, gap))
        })
        .collect();
    // Headings claim their spot first; then captions in reading order.
    jobs.sort_by(|a, b| {
        (b.2.cmp(&a.2))
            .then(b.1.max.y.total_cmp(&a.1.max.y))
            .then(a.1.min.x.total_cmp(&b.1.min.x))
    });
    let mut items = Vec::new();
    for (e, bounds, count, snap, gap) in jobs {
        let center = place(bounds, snap.pose.size, &taken, gap, count > 1);
        let pose = Pose {
            center,
            size: snap.pose.size,
            rot: 0.0,
        };
        taken.push(aabb_of(&pose));
        let Ok((_, mut tf, mut sprite, mut node)) = q.get_mut(e) else {
            continue;
        };
        manipulate::set_pose(&mut tf, Some(&mut sprite), &mut node, &pose);
        let after = NodeSnapshot { pose, ..snap };
        if after != snap {
            items.push((e, snap, after));
        }
    }
    if !items.is_empty() {
        undo.push(UndoEntry::Changed { items });
    }
}

// ---------------------------------------------------------------------------
// Editor
// ---------------------------------------------------------------------------

/// The text field that opens next to the selected images.
#[allow(clippy::too_many_arguments)]
pub fn draft_ui(
    mut contexts: bevy_egui::EguiContexts,
    mut draft: ResMut<NoteDraft>,
    mut undo: ResMut<UndoStack>,
    mut commands: Commands,
    mut zc: ResMut<ZCounter>,
    mut redraw: MessageWriter<RequestRedraw>,
    camera: Single<(&Camera, &GlobalTransform)>,
    view: Res<View>,
    tool: Res<DrawTool>,
    tabs: Res<Tabs>,
    mut q: NodeQ,
) -> Result {
    if draft.targets.is_empty() {
        return Ok(());
    }
    // Images can disappear mid-edit (remote delete, tab switch).
    draft.targets.retain(|e| q.contains(*e));
    let (camera, cam_tf) = *camera;
    let Ok(pos) = camera.world_to_viewport(cam_tf, draft.anchor.extend(0.0)) else {
        return Ok(());
    };
    let ctx = contexts.ctx_mut()?;
    let title = match draft.targets.len() {
        1 => "Context for this image".to_string(),
        n => format!("Context for {n} images"),
    };
    let save_key = if cfg!(target_os = "macos") {
        "Cmd+Enter"
    } else {
        "Ctrl+Enter"
    };

    let mut commit = false;
    let mut cancel = false;
    let area = egui::Area::new(egui::Id::new("refcanvas_note_draft"))
        .fixed_pos(egui::pos2(pos.x, pos.y))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_min_width(EDITOR_WIDTH);
                ui.label(title);
                let resp = ui.add(
                    egui::TextEdit::multiline(&mut draft.text)
                        .desired_width(EDITOR_WIDTH)
                        .desired_rows(3)
                        .hint_text(HINT),
                );
                ui.label(
                    egui::RichText::new(format!("{save_key} or click away to save, Esc to cancel"))
                        .small()
                        .weak(),
                );
                if draft.focus_me {
                    resp.request_focus();
                    draft.focus_me = false;
                }
                draft.had_focus |= resp.has_focus();
                if draft.had_focus {
                    let (escape, save) = ui.input(|i| {
                        (
                            i.key_pressed(egui::Key::Escape),
                            i.key_pressed(egui::Key::Enter) && i.modifiers.command,
                        )
                    });
                    cancel = escape;
                    commit = !escape && (save || resp.lost_focus());
                }
            });
        });
    draft.screen = Some(area.response.rect);
    if !cancel && !commit {
        return Ok(());
    }

    let draft = std::mem::take(&mut *draft);
    let body: String = draft
        .text
        .trim()
        .chars()
        .take(text::CARD_TEXT_LIMIT)
        .collect();
    if cancel || body.is_empty() || draft.targets.is_empty() {
        return Ok(());
    }
    let scale =
        (MIN_SCREEN_FONT * view.scale() as f32 / text::REF_FONT_PX).clamp(MIN_SCALE, MAX_SCALE);
    let about = ensure_keys(&mut q, &draft.targets);
    let size = estimated_size(&body, scale);
    let center = bounds_of(&q, &about).map_or(draft.anchor, |(bounds, count)| {
        place(bounds, size, &obstacles(&q, &[]), gap_for(scale), count > 1)
    });
    let pose = Pose {
        center,
        size,
        rot: 0.0,
    };
    let note = NoteInfo {
        about,
        wrap: true,
        scale,
    };
    let tab_id = tabs.active_id().unwrap_or(0);
    let z = zc.next();
    let entity = text::spawn_text(
        &mut commands,
        tab_id,
        true,
        None,
        body.clone(),
        tool.color,
        pose,
        z,
        None,
        false,
        None,
        note.clone(),
    );
    undo.push(UndoEntry::Added {
        items: vec![NodeRecord {
            entity,
            tab_id,
            link: None,
            data: NodeData::Text {
                body,
                color: tool.color,
                card: None,
                note,
            },
            snap: NodeSnapshot {
                pose,
                z,
                flip_x: false,
                flip_y: false,
                crop: Rect::from_corners(Vec2::ZERO, Vec2::ONE),
                px_scale: 1.0,
            },
        }],
    });
    // The idle loop may be napping; the new text still has to be laid out.
    redraw.write(RequestRedraw);
    Ok(())
}

// ---------------------------------------------------------------------------
// Dotted lines
// ---------------------------------------------------------------------------

/// Show what belongs together while an image or a note is selected: a dotted
/// line from the note to each selected image, fainter ones to the rest of the
/// group.
fn draw_links(
    mut gizmos: Gizmos<NoteLines>,
    selection: Res<Selection>,
    draft: Res<NoteDraft>,
    accent: Res<Accent>,
    camera: Single<(&Camera, &GlobalTransform)>,
    q: Query<(Entity, &Transform, &CanvasNode), Without<InactiveTab>>,
) {
    let (camera, cam_tf) = *camera;
    let strong = accent.base();
    let faint = accent.alpha(0.6);

    // The draft's editor is linked like the note it will become.
    if let Some(rect) = draft.screen
        && let Ok(a) = camera.viewport_to_world_2d(cam_tf, Vec2::new(rect.min.x, rect.min.y))
        && let Ok(b) = camera.viewport_to_world_2d(cam_tf, Vec2::new(rect.max.x, rect.max.y))
    {
        let editor = Pose {
            center: (a + b) * 0.5,
            size: (b - a).abs(),
            rot: 0.0,
        };
        for (_, tf, node) in draft.targets.iter().filter_map(|e| q.get(*e).ok()) {
            link_line(&mut gizmos, &editor, &current_pose(tf, node), strong);
        }
    }

    if selection.nodes.is_empty() {
        return;
    }
    let picked: HashSet<Uuid> = selection
        .nodes
        .iter()
        .filter_map(|e| q.get(*e).ok().and_then(|(_, _, node)| node.image_key()))
        .collect();
    let notes: Vec<(bool, Pose, &[Uuid])> = q
        .iter()
        .filter_map(|(e, tf, node)| {
            let about = node.about();
            let selected = selection.contains(e);
            (!about.is_empty() && (selected || about.iter().any(|key| picked.contains(key))))
                .then(|| (selected, current_pose(tf, node), about))
        })
        .collect();
    if notes.is_empty() {
        return;
    }
    let images: HashMap<Uuid, Pose> = q
        .iter()
        .filter_map(|(_, tf, node)| Some((node.image_key()?, current_pose(tf, node))))
        .collect();
    let wpp = world_per_logical_px(camera, cam_tf).unwrap_or(1.0) as f32;
    // The rest of the group is outlined too: a note sitting right against an
    // image leaves no room for a line.
    let mut outlined = HashSet::new();
    for (selected, mut pose, about) in notes {
        // Room between the glyphs and the outline.
        pose.size += Vec2::splat(10.0 * wpp);
        if !selected {
            outline(&mut gizmos, &pose, strong);
        }
        for key in about {
            if let Some(image) = images.get(key) {
                let color = if selected || picked.contains(key) {
                    strong
                } else {
                    faint
                };
                link_line(&mut gizmos, &pose, image, color);
                if !picked.contains(key) && outlined.insert(*key) {
                    outline(&mut gizmos, image, faint);
                }
            }
        }
    }
}

fn outline(gizmos: &mut Gizmos<NoteLines>, pose: &Pose, color: Color) {
    let iso = Isometry2d::new(pose.center, Rot2::radians(pose.rot));
    gizmos.rect_2d(iso, pose.size, color);
}

fn link_line(gizmos: &mut Gizmos<NoteLines>, note: &Pose, image: &Pose, color: Color) {
    let from = line_anchor(note, image.center);
    let to = line_anchor(image, note.center);
    // Overlapping boxes: the anchors have crossed, there is nothing to bridge.
    if (to - from).dot(image.center - note.center) > 0.0 {
        gizmos.line_2d(from, to, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAP: f32 = 10.0;

    fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect::from_center_size(Vec2::new(x, y), Vec2::new(w, h))
    }

    #[test]
    fn group_notes_sit_on_top_and_single_notes_below() {
        let bounds = rect(0.0, 0.0, 200.0, 100.0);
        let size = Vec2::new(80.0, 20.0);
        let heading = place(bounds, size, &[bounds], GAP, true);
        assert_eq!(heading, Vec2::new(-60.0, 70.0));
        let caption = place(bounds, size, &[bounds], GAP, false);
        assert_eq!(caption, Vec2::new(-60.0, -70.0));
    }

    #[test]
    fn notes_never_cover_other_nodes_even_inside_a_tight_grid() {
        let grid: Vec<Rect> = (0..25)
            .map(|i| rect((i % 5) as f32 * 110.0, (i / 5) as f32 * 110.0, 100.0, 100.0))
            .collect();
        let size = Vec2::new(90.0, 40.0);
        let mut taken = grid.clone();
        for image in &grid {
            let center = place(*image, size, &taken, GAP, false);
            let note = Rect::from_center_size(center, size);
            assert!(!taken.iter().any(|o| hit::rects_overlap(*o, note)));
            taken.push(note);
        }
    }

    #[test]
    fn an_edited_note_grows_away_from_its_images() {
        let images = rect(0.0, 0.0, 200.0, 100.0);
        let old = Vec2::new(80.0, 20.0);
        let new = Vec2::new(120.0, 60.0);
        for center in [
            Vec2::new(-60.0, 70.0),
            Vec2::new(-60.0, -70.0),
            Vec2::new(150.0, 40.0),
            Vec2::new(-150.0, 40.0),
        ] {
            let grown = regrow(center, old, new, Some(images));
            let note = Rect::from_center_size(grown, new);
            assert!(!hit::rects_overlap(images, note), "{center} -> {grown}");
            // Undoing the edit measures the old text again and shifts back.
            assert!((regrow(grown, new, old, Some(images)) - center).length() < 1e-3);
        }
    }
}
