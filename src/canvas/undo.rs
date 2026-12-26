//! Undo / redo (Cmd+Z / Cmd+Shift+Z / Cmd+Y on macOS, Ctrl elsewhere).
//!
//! The shortcut is matched on the *physical* key position, deliberately
//! independent of the keyboard layout: the bottom-left key next to X always
//! undoes, and the top-row key next to T always redoes. On a QWERTZ board those
//! are labelled Y and Z respectively.
//!
//! Entries are snapshots, not diffs: transforms restore exactly, and
//! add/remove entries carry the node data needed to respawn entities.

use bevy::prelude::*;
use bevy_egui::EguiContexts;

use super::manipulate::{ZCounter, current_pose, set_pose};
use super::node::{
    CanvasNode, Card, ImageData, ImageNode, ImageStroke, NodeKind, NodeSnapshot, NoteInfo,
    StrokeNode, TabOwner,
};
use super::selection::NodeQ;
use crate::project::tabs::Tabs;

/// What a record restores into.
pub enum NodeData {
    Image(ImageData),
    Frame { label: String },
    Text {
        body: String,
        color: u8,
        card: Option<Card>,
        note: NoteInfo,
    },
    Stroke(StrokeNode),
}

/// A node as it exists (or existed) on the canvas.
pub struct NodeRecord {
    pub entity: Entity,
    pub tab_id: u64,
    pub link: Option<String>,
    pub data: NodeData,
    pub snap: NodeSnapshot,
}

/// Attached-stroke list before and after an edit, for one image.
pub struct InkSnapshot {
    pub entity: Entity,
    pub before: Vec<ImageStroke>,
    pub after: Vec<ImageStroke>,
}

pub enum UndoEntry {
    /// Transform/flip/z changes on live nodes.
    Changed {
        items: Vec<(Entity, NodeSnapshot, NodeSnapshot)>,
    },
    /// Nodes were added (present now): undo removes them, redo re-adds.
    Added { items: Vec<NodeRecord> },
    /// Nodes were removed (gone now): undo re-adds them, redo removes.
    Removed { items: Vec<NodeRecord> },
    /// Attached strokes changed, and/or free-standing strokes were removed.
    Ink {
        images: Vec<InkSnapshot>,
        removed: Vec<NodeRecord>,
    },
    /// Per-image "hide strokes" toggle.
    StrokeVis {
        entity: Entity,
        before: bool,
        after: bool,
    },
    /// Text label contents or palette color. Sizes are the node box.
    TextBody {
        entity: Entity,
        before: String,
        after: String,
        before_color: u8,
        after_color: u8,
        before_size: Vec2,
        after_size: Vec2,
    },
    /// Optional link on any node.
    Link {
        entity: Entity,
        before: Option<String>,
        after: Option<String>,
    },
    /// Skill-tree connections, keyed by card identity so undo still finds the
    /// cards after a delete respawned them under new entities.
    CardEdges {
        items: Vec<CardEdgeChange>,
    },
    /// Which images a text is about: (text, keys before, keys after).
    About {
        items: Vec<(Entity, Vec<uuid::Uuid>, Vec<uuid::Uuid>)>,
    },
}

/// One card's connection list before and after an edit.
#[derive(Clone, Debug, PartialEq)]
pub struct CardEdgeChange {
    pub key: uuid::Uuid,
    pub before: Vec<uuid::Uuid>,
    pub after: Vec<uuid::Uuid>,
}

#[derive(Resource, Default)]
pub struct UndoStack {
    pub past: Vec<UndoEntry>,
    pub future: Vec<UndoEntry>,
}

const MAX_UNDO: usize = 200;

impl UndoStack {
    pub fn push(&mut self, entry: UndoEntry) {
        self.past.push(entry);
        self.future.clear();
        while self.past.len() > MAX_UNDO {
            self.past.remove(0);
        }
    }
}

pub fn snapshot_of(tf: &Transform, node: &CanvasNode, sprite: &Sprite) -> NodeSnapshot {
    let (crop, px_scale) = node
        .image()
        .map(|i| (i.data.crop, i.data.px_scale))
        .unwrap_or((Rect::from_corners(Vec2::ZERO, Vec2::ONE), 1.0));
    NodeSnapshot {
        pose: current_pose(tf, node),
        z: tf.translation.z,
        flip_x: sprite.flip_x,
        flip_y: sprite.flip_y,
        crop,
        px_scale,
    }
}

pub fn apply_snapshot(
    tf: &mut Transform,
    mut sprite: Option<&mut Sprite>,
    node: &mut CanvasNode,
    snap: &NodeSnapshot,
) {
    if let Some(img) = node.image_mut() {
        img.data.crop = snap.crop;
        img.data.px_scale = snap.px_scale;
    }
    set_pose(tf, sprite.as_deref_mut(), node, &snap.pose);
    tf.translation.z = snap.z;
    if let Some(sprite) = sprite {
        sprite.flip_x = snap.flip_x;
        sprite.flip_y = snap.flip_y;
    }
}

/// Respawn a node from a record (used by undo of deletes / redo of adds).
fn respawn(
    commands: &mut Commands,
    zc: &mut ZCounter,
    record: &NodeRecord,
    visible: bool,
) -> Entity {
    let entity = match &record.data {
        NodeData::Image(data) => {
            let preview = data.preview.clone();
            commands
                .spawn((
                    CanvasNode {
                        node_id: None, // fresh id when a deleted node is re-added
                        kind: NodeKind::Image(ImageNode {
                            data: data.clone(),
                            full: None,
                            full_incoming: None,
                            sampler_nearest: false,
                            pending_cpu_free: None,
                            resident_bytes: 0,
                            last_needed: 0.0,
                            sprite_material: None,
                        }),
                        size: record.snap.pose.size,
                        rotation: record.snap.pose.rot,
                        link: record.link.clone(),
                    },
                    Sprite {
                        image: preview,
                        custom_size: Some(record.snap.pose.size),
                        // Preview tier (see `ImageData::tier_rect_of`).
                        rect: Some(ImageData::tier_rect_of(
                            record.snap.crop,
                            data.natural,
                            data.preview_size,
                            false,
                        )),
                        flip_x: record.snap.flip_x,
                        flip_y: record.snap.flip_y,
                        ..default()
                    },
                    Transform {
                        translation: Vec3::new(
                            record.snap.pose.center.x,
                            record.snap.pose.center.y,
                            record.snap.z,
                        ),
                        rotation: Quat::from_rotation_z(record.snap.pose.rot),
                        ..default()
                    },
                    TabOwner(record.tab_id),
                    if visible {
                        Visibility::Inherited
                    } else {
                        Visibility::Hidden
                    },
                ))
                .id()
        }
        NodeData::Frame { label } => super::frames::spawn_frame(
            commands,
            record.tab_id,
            visible,
            None,
            label.clone(),
            record.snap.pose,
            record.snap.z,
            record.link.clone(),
        ),
        NodeData::Text {
            body,
            color,
            card,
            note,
        } => super::text::spawn_text(
            commands,
            record.tab_id,
            visible,
            None,
            body.clone(),
            *color,
            record.snap.pose,
            record.snap.z,
            record.link.clone(),
            true,
            card.clone(),
            note.clone(),
        ),
        NodeData::Stroke(stroke) => super::ink::spawn_stroke_node(
            commands,
            record.tab_id,
            visible,
            None,
            stroke.clone(),
            record.snap.pose,
            record.snap.z,
            record.link.clone(),
        ),
    };
    // Keep the z counter above everything we restore.
    zc.0 = zc.0.max(record.snap.z);
    entity
}

pub fn records_of(entities: &[Entity], active_tab: u64, q: &NodeQ) -> Vec<NodeRecord> {
    entities
        .iter()
        .filter_map(|e| {
            let (_, tf, sprite, node) = q.get(*e).ok()?;
            let data = match &node.kind {
                NodeKind::Image(img) => NodeData::Image(ImageData {
                    // A respawn gets a new node id; keep context notes attached.
                    key: node.image_key(),
                    ..img.data.clone()
                }),
                NodeKind::Frame(frame) => NodeData::Frame {
                    label: frame.label.clone(),
                },
                NodeKind::Text(text) => NodeData::Text {
                    body: text.body.clone(),
                    color: text.color,
                    card: text.card.clone(),
                    note: text.note.clone(),
                },
                NodeKind::Stroke(stroke) => NodeData::Stroke(stroke.clone()),
            };
            Some(NodeRecord {
                entity: *e,
                tab_id: active_tab,
                link: node.link.clone(),
                data,
                snap: snapshot_of(tf, node, sprite),
            })
        })
        .collect()
}

/// Undo/redo: `Z` alone (or Ctrl+Z) undoes; Shift+Z, Ctrl+Shift+Z or Ctrl+Y
/// redo.
///
/// Keys are matched by the *logical* character, so QWERTZ (Z and Y swapped)
/// undoes with the key labelled Z and redos with the key labelled Y.
pub fn undo_redo(
    keys: Res<ButtonInput<KeyCode>>,
    chord_mem: Res<crate::canvas::ChordMemory>,
    chord_frame: Res<super::lod::FrameCounter>,
    mut contexts: EguiContexts,
    mut stack: ResMut<UndoStack>,
    mut commands: Commands,
    mut zc: ResMut<ZCounter>,
    tabs: Res<Tabs>,
    mut q: NodeQ,
) {
    if super::egui_keyboard_busy(&mut contexts) {
        return;
    }
    let command = crate::canvas::command_down(&keys, &chord_mem, chord_frame.0);
    let shift = crate::canvas::shift_down(&keys, &chord_mem, chord_frame.0);

    // `KeyCode` names the US physical position, so this is layout-independent:
    // `KeyZ` is the bottom-left key (labelled Y on QWERTZ) and `KeyY` is the
    // top-row key (labelled Z on QWERTZ).
    let (undo, redo) = undo_redo_intent(
        keys.just_pressed(KeyCode::KeyZ),
        keys.just_pressed(KeyCode::KeyY),
        command,
        shift,
    );

    if !undo && !redo {
        return;
    }

    let active = tabs.active_id().unwrap_or(0);
    if undo {
        if let Some(entry) = stack.past.pop() {
            let redo_entry = apply(entry, &mut commands, &mut zc, &active, &mut q, true);
            stack.future.push(redo_entry);
        }
    } else if let Some(entry) = stack.future.pop() {
        let undo_entry = apply(entry, &mut commands, &mut zc, &active, &mut q, false);
        stack.past.push(undo_entry);
    }
}

/// Physical-key mapping: `z` is the bottom-left key next to X, `y` the top-row
/// key next to T. The modifier is Cmd on macOS, Ctrl elsewhere.
fn undo_redo_intent(z: bool, y: bool, command: bool, shift: bool) -> (bool, bool) {
    (z && !shift, (z && shift) || (command && y))
}

/// Apply an entry in reverse (`undoing`) or forward direction; returns the
/// entry to push onto the opposite stack.
fn apply(
    entry: UndoEntry,
    commands: &mut Commands,
    zc: &mut ZCounter,
    active_tab: &u64,
    q: &mut NodeQ,
    undoing: bool,
) -> UndoEntry {
    match entry {
        UndoEntry::Changed { items } => {
            info!("apply Changed: {} items, undoing={undoing}", items.len());
            for (e, before, after) in &items {
                let target = if undoing { before } else { after };
                if let Ok((_, mut tf, mut sprite, mut node)) = q.get_mut(*e) {
                    apply_snapshot(&mut tf, Some(&mut sprite), &mut node, target);
                }
            }
            UndoEntry::Changed { items }
        }
        UndoEntry::Added { mut items } => {
            if undoing {
                for record in &mut items {
                    if let Ok((_, _, _, node)) = q.get(record.entity) {
                        // Notes written since the add refer to this key.
                        if let NodeData::Image(data) = &mut record.data {
                            data.key = node.image_key();
                        }
                        commands.entity(record.entity).despawn();
                    }
                }
            } else {
                for record in &mut items {
                    record.entity = respawn(commands, zc, record, record.tab_id == *active_tab);
                }
            }
            UndoEntry::Added { items }
        }
        UndoEntry::Removed { mut items } => {
            if undoing {
                for record in &mut items {
                    record.entity = respawn(commands, zc, record, record.tab_id == *active_tab);
                }
            } else {
                for record in &items {
                    if q.get(record.entity).is_ok() {
                        commands.entity(record.entity).despawn();
                    }
                }
            }
            UndoEntry::Removed { items }
        }
        UndoEntry::Ink {
            images,
            mut removed,
        } => {
            if undoing {
                for snap in &images {
                    if let Ok((_, _, _, mut node)) = q.get_mut(snap.entity)
                        && let Some(img) = node.image_mut()
                    {
                        img.data.strokes = snap.before.clone();
                    }
                }
                for record in &mut removed {
                    record.entity = respawn(commands, zc, record, record.tab_id == *active_tab);
                }
            } else {
                for snap in &images {
                    if let Ok((_, _, _, mut node)) = q.get_mut(snap.entity)
                        && let Some(img) = node.image_mut()
                    {
                        img.data.strokes = snap.after.clone();
                    }
                }
                for record in &removed {
                    if q.get(record.entity).is_ok() {
                        commands.entity(record.entity).despawn();
                    }
                }
            }
            UndoEntry::Ink { images, removed }
        }
        UndoEntry::StrokeVis {
            entity,
            before,
            after,
        } => {
            let hidden = if undoing { before } else { after };
            if let Ok((_, _, _, mut node)) = q.get_mut(entity)
                && let Some(img) = node.image_mut()
            {
                img.data.strokes_hidden = hidden;
            }
            UndoEntry::StrokeVis {
                entity,
                before,
                after,
            }
        }
        UndoEntry::TextBody {
            entity,
            before,
            after,
            before_color,
            after_color,
            before_size,
            after_size,
        } => {
            let (body, color, size) = if undoing {
                (before.clone(), before_color, before_size)
            } else {
                (after.clone(), after_color, after_size)
            };
            if let Ok((_, _, mut sprite, mut node)) = q.get_mut(entity)
                && let Some(text) = node.kind.text_mut()
            {
                text.body = body;
                text.color = color;
                text.revision = text.revision.wrapping_add(1);
                if text.note.wrap && before != after {
                    // Measure again, so `note::settle` also reverses the shift
                    // that kept the note clear of its images.
                    text.fit_wait = 2;
                } else {
                    text.fitted_revision = text.revision;
                    text.fit_wait = 0;
                    node.size = size;
                    sprite.custom_size = Some(size);
                }
            }
            UndoEntry::TextBody {
                entity,
                before,
                after,
                before_color,
                after_color,
                before_size,
                after_size,
            }
        }
        UndoEntry::Link {
            entity,
            before,
            after,
        } => {
            let value = if undoing {
                before.clone()
            } else {
                after.clone()
            };
            if let Ok((_, _, _, mut node)) = q.get_mut(entity) {
                node.link = value;
            }
            UndoEntry::Link {
                entity,
                before,
                after,
            }
        }
        UndoEntry::CardEdges { items } => {
            for change in &items {
                let edges = if undoing {
                    &change.before
                } else {
                    &change.after
                };
                for (_, _, _, mut node) in q.iter_mut() {
                    if let Some(card) = node.kind.card_mut()
                        && card.key == change.key
                    {
                        card.edges = edges.clone();
                        break;
                    }
                }
            }
            UndoEntry::CardEdges { items }
        }
        UndoEntry::About { items } => {
            for (entity, before, after) in &items {
                if let Ok((_, _, _, mut node)) = q.get_mut(*entity)
                    && let Some(text) = node.kind.text_mut()
                {
                    text.note.about = if undoing { before } else { after }.clone();
                }
            }
            UndoEntry::About { items }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::undo_redo_intent;

    #[test]
    fn undo_uses_the_bottom_left_key_regardless_of_layout() {
        // Bottom-left physical key (labelled Y on QWERTZ): bare or with the
        // command modifier, with or without Shift.
        assert_eq!(undo_redo_intent(true, false, false, false), (true, false));
        assert_eq!(undo_redo_intent(true, false, true, false), (true, false));
        assert_eq!(undo_redo_intent(true, false, true, true), (false, true));
    }

    #[test]
    fn redo_uses_the_top_row_key_with_the_command_modifier() {
        // Top-row physical key (labelled Z on QWERTZ) only redoes with Cmd/Ctrl.
        assert_eq!(undo_redo_intent(false, true, true, false), (false, true));
        assert_eq!(undo_redo_intent(false, true, false, false), (false, false));
    }
}
