//! Text label nodes. A label is an ordinary canvas node: it moves, scales,
//! rotates and deletes with the same gizmos as an image. Scaling changes
//! `CanvasNode::size`; the glyph mesh is a child whose scale maps the laid-out
//! text onto that box. The typeface is IBM Plex Sans (OFL), bundled in the binary.

use bevy::prelude::*;
use bevy::sprite::Anchor;
use bevy::text::{Font, FontSource, Justify, TextBounds, TextLayout, TextLayoutInfo};

use super::camera::View;
use super::hit;
use super::manipulate::{self, ZCounter};
use super::node::{CanvasNode, Card, GraphCard, NodeKind, NoteInfo, Pose, TabOwner, TextNode};
use super::palette;
use super::undo::{UndoEntry, UndoStack};
use crate::project::oplog::NodeId;

/// Parent entity of a label's [`Text2d`].
#[derive(Component)]
pub struct TextBody(pub Entity);

#[derive(Resource)]
pub struct LabelFont(pub Handle<Font>);

#[derive(Resource, Default)]
pub struct TextEdit {
    pub target: Option<Entity>,
    pub text: String,
    pub focus_me: bool,
    /// Select the whole buffer once after a new label is created, so the
    /// first key replaces the "Label" placeholder.
    pub select_all: bool,
    pub had_focus: bool,
    /// Last primary press, shared with link double-click detection.
    pub last_press: Option<(std::time::Instant, Entity)>,
}

pub const REF_FONT_PX: f32 = 64.0;
/// World height of a label the first time it is measured.
const DEFAULT_HEIGHT: f32 = 36.0;
/// Card wrap width in the label font's layout pixels.
pub const CARD_WRAP_PX: f32 = 720.0;
/// Paragraph wrap width in layout pixels, roughly 40 characters.
pub const NOTE_WRAP_PX: f32 = 1280.0;
/// Default card width in world units. Height grows with the wrapped text.
pub const CARD_WIDTH: f32 = 260.0;
/// Hub cards start wider so a branch reads as more important, like a Notable.
pub const HUB_WIDTH: f32 = 300.0;
/// Padding inside a card, world units, before the user scales it.
pub const CARD_PAD: f32 = 14.0;
const CARD_MIN_HEIGHT: f32 = 52.0;
const CARD_TEXT: Color = Color::srgb(0.95, 0.95, 0.95);
/// Cards may hold a skill description; plain labels stay short.
pub const CARD_TEXT_LIMIT: usize = 2000;
const LABEL_TEXT_LIMIT: usize = 500;

/// Conservative box for a card before the real text layout lands.
/// Layout uses this so pasted skill cards do not overlap once they grow.
pub fn estimated_card_size(body: &str, hub: bool) -> Vec2 {
    let width = if hub { HUB_WIDTH } else { CARD_WIDTH };
    let pad = CARD_PAD * (width / CARD_WIDTH).max(0.25);
    let inner = (width - pad * 2.0).max(8.0);
    let scale = inner / CARD_WRAP_PX;
    // IBM Plex Sans averages a bit over half an em per character.
    let chars_per_line = (CARD_WRAP_PX / (REF_FONT_PX * 0.55)).max(8.0);
    let mut lines = 0.0f32;
    for para in body.split('\n') {
        let chars = para.chars().count() as f32;
        lines += (chars / chars_per_line).ceil().max(1.0);
    }
    let line_h = REF_FONT_PX * 1.3 * scale;
    let height = (lines * line_h + pad * 2.0).max(CARD_MIN_HEIGHT * (width / CARD_WIDTH));
    Vec2::new(width, height)
}

/// Dark fill tinted with the card's palette color.
pub fn card_fill(color: u8) -> Color {
    let c = palette::color(color).to_srgba();
    Color::srgb(
        c.red * 0.22 + 0.10,
        c.green * 0.22 + 0.10,
        c.blue * 0.22 + 0.10,
    )
}

/// A wrapped text whose box was just measured, for [`super::note::settle`].
pub struct Refit {
    pub entity: Entity,
    pub old: Vec2,
    pub new: Vec2,
    /// The first measurement after the text was created.
    pub first: bool,
}

#[derive(Resource, Default)]
pub struct Refits(pub Vec<Refit>);

pub struct TextPlugin;

impl Plugin for TextPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<TextEdit>()
            .add_systems(Startup, load_font)
            .init_resource::<Refits>()
            .add_systems(
                Update,
                (sync_labels, super::note::settle)
                    .chain()
                    .in_set(super::CanvasLateSet),
            )
            .add_systems(bevy_egui::EguiPrimaryContextPass, edit_ui);
    }
}

fn load_font(mut commands: Commands, mut fonts: ResMut<Assets<Font>>) {
    let bytes = include_bytes!("../../assets/fonts/IBMPlexSans-Regular.ttf").to_vec();
    commands.insert_resource(LabelFont(fonts.add(Font::from_bytes(bytes))));
}

pub fn spawn_text(
    commands: &mut Commands,
    tab_id: u64,
    visible: bool,
    node_id: Option<NodeId>,
    body: String,
    color: u8,
    pose: Pose,
    z: f32,
    link: Option<String>,
    fitted: bool,
    card: Option<Card>,
    note: NoteInfo,
) -> Entity {
    let revision = 1;
    let is_card = card.is_some();
    let wrap = note.wrap && !is_card;
    let node = commands
        .spawn((
            CanvasNode {
                node_id,
                kind: NodeKind::Text(TextNode {
                    body: body.clone(),
                    color,
                    revision,
                    fitted_revision: if fitted { revision } else { 0 },
                    fit_wait: if fitted { 0 } else { 2 },
                    card,
                    note,
                }),
                size: pose.size,
                rotation: pose.rot,
                link,
            },
            Sprite::from_color(
                if is_card {
                    card_fill(color)
                } else {
                    Color::NONE
                },
                pose.size.max(Vec2::splat(1.0)),
            ),
            Transform {
                translation: Vec3::new(pose.center.x, pose.center.y, z),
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
    let body_entity = commands
        .spawn((
            Text2d::new(body),
            TextFont {
                font_size: bevy::text::FontSize::Px(REF_FONT_PX),
                ..default()
            },
            TextColor(if is_card {
                CARD_TEXT
            } else {
                palette::color(color)
            }),
            Anchor::CENTER,
            Transform::from_xyz(0.0, 0.0, 0.1),
            TextBody(node),
            TabOwner(tab_id),
            ChildOf(node),
        ))
        .id();
    if is_card {
        commands.entity(node).insert(GraphCard);
        commands.entity(body_entity).insert((
            TextBounds::new_horizontal(CARD_WRAP_PX),
            TextLayout::justify(Justify::Center),
        ));
    } else if wrap {
        commands.entity(body_entity).insert((
            TextBounds::new_horizontal(NOTE_WRAP_PX),
            TextLayout::justify(Justify::Left),
        ));
    }
    if !visible {
        commands.entity(node).insert(super::node::InactiveTab);
    }
    node
}

/// Create a label at `center` and open the in-place editor.
pub fn create_text(
    commands: &mut Commands,
    zc: &mut ZCounter,
    undo: &mut UndoStack,
    tab_id: u64,
    center: Vec2,
    color: u8,
    edit: &mut TextEdit,
) -> Entity {
    let pose = Pose {
        center,
        size: Vec2::new(120.0, DEFAULT_HEIGHT),
        rot: 0.0,
    };
    let z = zc.next();
    let body = "Label".to_string();
    let entity = spawn_text(
        commands,
        tab_id,
        true,
        None,
        body.clone(),
        color,
        pose,
        z,
        None,
        false,
        None,
        NoteInfo::default(),
    );
    undo.push(UndoEntry::Added {
        items: vec![super::undo::NodeRecord {
            entity,
            tab_id,
            link: None,
            data: super::undo::NodeData::Text {
                body: body.clone(),
                color,
                card: None,
                note: NoteInfo::default(),
            },
            snap: super::node::NodeSnapshot {
                pose,
                z,
                flip_x: false,
                flip_y: false,
                crop: Rect::from_corners(Vec2::ZERO, Vec2::ONE),
                px_scale: 1.0,
            },
        }],
    });
    edit.target = Some(entity);
    edit.text = body;
    edit.focus_me = true;
    edit.select_all = true;
    edit.had_focus = false;
    entity
}

/// Create a skill-tree card at `center` and open the in-place editor.
pub fn create_card(
    commands: &mut Commands,
    zc: &mut ZCounter,
    undo: &mut UndoStack,
    tab_id: u64,
    center: Vec2,
    color: u8,
    edit: &mut TextEdit,
) -> Entity {
    let card = Card::fresh();
    let pose = Pose {
        center,
        size: Vec2::new(CARD_WIDTH, CARD_MIN_HEIGHT),
        rot: 0.0,
    };
    let z = zc.next();
    let body = "Node".to_string();
    let entity = spawn_text(
        commands,
        tab_id,
        true,
        None,
        body.clone(),
        color,
        pose,
        z,
        None,
        false,
        Some(card.clone()),
        NoteInfo::default(),
    );
    undo.push(UndoEntry::Added {
        items: vec![super::undo::NodeRecord {
            entity,
            tab_id,
            link: None,
            data: super::undo::NodeData::Text {
                body: body.clone(),
                color,
                card: Some(card),
                note: NoteInfo::default(),
            },
            snap: super::node::NodeSnapshot {
                pose,
                z,
                flip_x: false,
                flip_y: false,
                crop: Rect::from_corners(Vec2::ZERO, Vec2::ONE),
                px_scale: 1.0,
            },
        }],
    });
    edit.target = Some(entity);
    edit.text = body;
    edit.focus_me = true;
    edit.select_all = true;
    edit.had_focus = false;
    entity
}

/// Spawn a card with known text and connections, without opening the editor.
/// Used by table paste.
pub fn spawn_card_record(
    commands: &mut Commands,
    zc: &mut ZCounter,
    tab_id: u64,
    body: String,
    color: u8,
    pose: Pose,
    card: Card,
) -> super::undo::NodeRecord {
    let z = zc.next();
    let entity = spawn_text(
        commands,
        tab_id,
        true,
        None,
        body.clone(),
        color,
        pose,
        z,
        None,
        false,
        Some(card.clone()),
        NoteInfo::default(),
    );
    super::undo::NodeRecord {
        entity,
        tab_id,
        link: None,
        data: super::undo::NodeData::Text {
            body,
            color,
            card: Some(card),
            note: NoteInfo::default(),
        },
        snap: super::node::NodeSnapshot {
            pose,
            z,
            flip_x: false,
            flip_y: false,
            crop: Rect::from_corners(Vec2::ZERO, Vec2::ONE),
            px_scale: 1.0,
        },
    }
}

fn sync_labels(
    font: Option<Res<LabelFont>>,
    mut undo: ResMut<UndoStack>,
    mut refits: ResMut<Refits>,
    mut nodes: Query<(&mut CanvasNode, &mut Sprite), Without<TextBody>>,
    mut labels: Query<
        (
            &TextBody,
            &mut Transform,
            &mut Text2d,
            &mut TextColor,
            &mut TextFont,
            &TextLayoutInfo,
        ),
        Without<CanvasNode>,
    >,
) {
    let Some(font) = font else {
        return;
    };
    for (body, mut tf, mut text, mut color, mut text_font, layout) in &mut labels {
        let Ok((mut node, mut sprite)) = nodes.get_mut(body.0) else {
            continue;
        };
        let height_now = node.size.y;
        let width_now = node.size.x;
        let logical = layout.size / layout.scale_factor.max(1e-4);
        let mut fitted_size = None;
        let mut first_fit = false;
        // Glyph scale of a wrapped text whose box is not measured yet.
        let mut unfitted_scale = None;
        let is_card;
        let wrap;
        {
            let Some(label) = node.kind.text_mut() else {
                continue;
            };
            is_card = label.card.is_some();
            wrap = label.note.wrap && !is_card;
            let handle = FontSource::Handle(font.0.clone());
            if text_font.font != handle {
                text_font.font = handle;
            }
            let want = if is_card {
                CARD_TEXT
            } else {
                palette::color(label.color)
            };
            if color.0 != want {
                color.0 = want;
            }
            if is_card {
                let fill = card_fill(label.color);
                if sprite.color != fill {
                    sprite.color = fill;
                }
            }
            if text.0 != label.body {
                text.0 = label.body.clone();
                label.fit_wait = label.fit_wait.max(2);
                continue;
            }
            if label.fit_wait > 0 {
                label.fit_wait -= 1;
            }
            if logical.x >= 1.0
                && logical.y >= 1.0
                && label.fitted_revision != label.revision
                && label.fit_wait == 0
            {
                first_fit = label.fitted_revision == 0;
                if wrap {
                    fitted_size = Some((logical * label.note.scale).max(Vec2::splat(1.0)));
                } else if is_card {
                    let width = if label.fitted_revision == 0 {
                        width_now.max(CARD_WIDTH)
                    } else {
                        width_now.max(8.0)
                    };
                    let pad = CARD_PAD * (width / CARD_WIDTH).max(0.25);
                    let inner = (width - pad * 2.0).max(8.0);
                    let scale = inner / logical.x.max(1.0);
                    let height = (logical.y * scale + pad * 2.0).max(CARD_MIN_HEIGHT * (width / CARD_WIDTH));
                    fitted_size = Some(Vec2::new(width, height));
                } else {
                    let height = if label.fitted_revision == 0 {
                        DEFAULT_HEIGHT
                    } else {
                        height_now.max(8.0)
                    };
                    let aspect = logical.x / logical.y.max(1.0);
                    fitted_size = Some(Vec2::new((height * aspect).max(8.0), height));
                }
                label.fitted_revision = label.revision;
            }
            if wrap && logical.y >= 1.0 {
                if label.fitted_revision != label.revision {
                    unfitted_scale = Some(label.note.scale);
                } else if fitted_size.is_none() && label.fit_wait == 0 {
                    // The layout matches the box: follow a manual resize.
                    label.note.scale = height_now / logical.y;
                }
            }
        }
        if let Some(size) = fitted_size {
            if wrap {
                refits.0.push(Refit {
                    entity: body.0,
                    old: node.size,
                    new: size,
                    first: first_fit,
                });
            }
            node.size = size;
            sprite.custom_size = Some(size);
            note_text_size(&mut undo, body.0, size);
        }
        if logical.x < 1.0 || logical.y < 1.0 {
            continue;
        }
        if let Some(scale) = unfitted_scale {
            set_label_transform(&mut tf, scale, wrap_offset(logical.x));
            continue;
        }
        if is_card {
            // Scale the wrapped block to the padded card. Width stays the
            // card width so wrapping does not change when the card is scaled.
            let pad = CARD_PAD * (node.size.x / CARD_WIDTH).max(0.25);
            let inner = Vec2::new(
                (node.size.x - pad * 2.0).max(1.0),
                (node.size.y - pad * 2.0).max(1.0),
            );
            let scale = (inner.x / logical.x.max(1.0)).min(inner.y / logical.y.max(1.0));
            let want_scale = Vec3::new(scale, scale, 1.0);
            if tf.scale != want_scale {
                tf.scale = want_scale;
            }
            continue;
        }
        // Keep the box at the glyph aspect (height wins) and scale both axes
        // by the same factor, so a resize never stretches the letters.
        let width = (node.size.y * logical.x / logical.y.max(1.0)).max(1.0);
        if (node.size.x - width).abs() > 0.5 {
            node.size.x = width;
            sprite.custom_size = Some(node.size);
        }
        let scale = node.size.y / logical.y.max(1.0);
        let offset = if wrap { wrap_offset(logical.x) } else { 0.0 };
        set_label_transform(&mut tf, scale, offset);
    }
}

/// Bevy anchors a bounded text by its bounds, not by its glyphs. Layout pixels
/// to shift a left-aligned paragraph so that its glyphs are centered.
fn wrap_offset(width: f32) -> f32 {
    (NOTE_WRAP_PX - width) * 0.5
}

fn set_label_transform(tf: &mut Mut<Transform>, scale: f32, offset: f32) {
    let want_scale = Vec3::new(scale, scale, 1.0);
    if tf.scale != want_scale {
        tf.scale = want_scale;
    }
    let x = offset * scale;
    if tf.translation.x != x {
        tf.translation.x = x;
    }
}

fn note_text_size(undo: &mut UndoStack, entity: Entity, size: Vec2) {
    for entry in undo.past.iter_mut().rev() {
        match entry {
            UndoEntry::Added { items } => {
                for item in items.iter_mut() {
                    if item.entity == entity {
                        item.snap.pose.size = size;
                        return;
                    }
                }
            }
            UndoEntry::TextBody {
                entity: id,
                after_size,
                ..
            } if *id == entity => {
                *after_size = size;
                return;
            }
            _ => {}
        }
    }
}

fn edit_ui(
    mut contexts: bevy_egui::EguiContexts,
    mut edit: ResMut<TextEdit>,
    mut undo: ResMut<UndoStack>,
    camera: Single<(&Camera, &GlobalTransform)>,
    view: Res<View>,
    mut q: super::selection::NodeQ,
) -> Result {
    let Some(target) = edit.target else {
        return Ok(());
    };
    let Ok((_, tf, _sprite, mut node)) = q.get_mut(target) else {
        edit.target = None;
        return Ok(());
    };
    if !node.kind.is_text() {
        edit.target = None;
        return Ok(());
    }
    let ctx = contexts.ctx_mut()?;
    let wpp = (view.scale() as f32).max(1e-4);
    let pose = manipulate::current_pose(&tf, &node);
    let anchor = hit::corner_world(&pose, 0);
    let (camera, cam_tf) = *camera;
    let Ok(pos) = camera.world_to_viewport(cam_tf, anchor.extend(0.0)) else {
        return Ok(());
    };
    let width = (node.size.x / wpp).clamp(140.0, 420.0);

    let mut commit = false;
    let mut cancel = false;
    bevy_egui::egui::Area::new(bevy_egui::egui::Id::new("refcanvas_text_edit"))
        .fixed_pos(bevy_egui::egui::pos2(pos.x, pos.y))
        .order(bevy_egui::egui::Order::Foreground)
        .show(ctx, |ui| {
            bevy_egui::egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_min_width(width);
                let resp = ui.add(
                    bevy_egui::egui::TextEdit::multiline(&mut edit.text)
                        .desired_width(width)
                        .desired_rows(3)
                        .hint_text(if node.about().is_empty() {
                            "Label"
                        } else {
                            super::note::HINT
                        }),
                );
                if edit.focus_me {
                    resp.request_focus();
                    edit.focus_me = false;
                }
                if edit.select_all {
                    let end = edit.text.chars().count();
                    let mut state = bevy_egui::egui::TextEdit::load_state(ui.ctx(), resp.id)
                        .unwrap_or_default();
                    state
                        .cursor
                        .set_char_range(Some(bevy_egui::egui::text::CCursorRange::two(
                            bevy_egui::egui::text::CCursor::new(0),
                            bevy_egui::egui::text::CCursor::new(end),
                        )));
                    state.store(ui.ctx(), resp.id);
                    edit.select_all = false;
                }
                if resp.has_focus() {
                    edit.had_focus = true;
                }
                if edit.had_focus {
                    let (escape, commit_key) = ui.input(|i| {
                        (
                            i.key_pressed(bevy_egui::egui::Key::Escape),
                            i.key_pressed(bevy_egui::egui::Key::Enter) && i.modifiers.command,
                        )
                    });
                    if escape {
                        cancel = true;
                    } else if commit_key || resp.lost_focus() {
                        commit = true;
                    }
                }
            });
        });

    if cancel {
        edit.target = None;
    } else if commit {
        let wrapped = node.kind.text().is_some_and(|text| text.note.wrap);
        let limit = if wrapped || node.kind.card().is_some() {
            CARD_TEXT_LIMIT
        } else {
            LABEL_TEXT_LIMIT
        };
        let next = edit.text.trim().chars().take(limit).collect::<String>();
        let before_size = node.size;
        if let Some(label) = node.kind.text_mut()
            && !next.is_empty()
            && next != label.body
        {
            let before = std::mem::replace(&mut label.body, next);
            let color = label.color;
            label.revision = label.revision.wrapping_add(1);
            label.fit_wait = 2;
            let after = label.body.clone();
            undo.push(UndoEntry::TextBody {
                entity: target,
                before,
                after,
                before_color: color,
                after_color: color,
                before_size,
                after_size: before_size,
            });
        }
        edit.target = None;
    }
    Ok(())
}
