//! Skill-tree cards: connection lines, hover handles, and connect/reconnect.
//!
//! Cards are text nodes marked [`GraphCard`]. Image-only boards never enter
//! these queries. Every line shares one mesh that is rebuilt only when a card
//! or a connection changes.

use std::collections::HashMap;

use bevy::asset::RenderAssetUsages;
use bevy::mesh::{Indices, Mesh, PrimitiveTopology};
use bevy::ecs::system::ParamSet;
use bevy::prelude::*;
use bevy::sprite_render::{ColorMaterial, MeshMaterial2d};
use uuid::Uuid;

use super::camera::{self, View};
use super::draw::DrawTool;
use super::egui_pointer_busy;
use super::hit::{self, edge_world};
use super::manipulate::{ZCounter, current_pose};
use super::node::{CanvasNode, GraphCard, InactiveTab, Pose, TabOwner};
use super::palette;
use super::selection::{self, Interaction, NodeQ, Selection};
use super::text::{self, TextEdit};
use super::touch::Pointer;
use super::undo::{CardEdgeChange, UndoEntry, UndoStack};
use crate::project::tabs::Tabs;

/// Line hit slop and handle radius, logical pixels.
const LINE_HIT_PX: f32 = 8.0;
const HANDLE_HIT_PX: f32 = 11.0;
const HANDLE_GAP_PX: f32 = 12.0;
const LINE_WIDTH: f32 = 3.0;
/// Lines sit under cards (nodes start at z = 1).
const LINE_Z: f32 = 0.4;

type CardQ<'w, 's> = Query<
    'w,
    's,
    (Entity, &'static Transform, &'static CanvasNode),
    (With<GraphCard>, Without<InactiveTab>),
>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EdgeId {
    pub a: Uuid,
    pub b: Uuid,
}

impl EdgeId {
    pub fn new(a: Uuid, b: Uuid) -> Self {
        if a <= b {
            Self { a, b }
        } else {
            Self { a: b, b: a }
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum ConnectDrag {
    /// Dragging a new link out of `from`.
    Fresh { from: Uuid },
    /// Dragging one end of an existing link. `fixed` stays put.
    Rewire { edge: EdgeId, fixed: Uuid },
}

#[derive(Resource, Default)]
pub struct GraphUi {
    pub hover: Option<Entity>,
    pub selected: Option<EdgeId>,
    pub drag: Option<ConnectDrag>,
    pub cursor: Vec2,
}

#[derive(Component)]
struct EdgeLayer;

#[derive(Resource)]
struct EdgeLayerState {
    entity: Entity,
    stamp: u64,
}

pub struct GraphPlugin;

impl Plugin for GraphPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<GraphUi>()
            .add_systems(Startup, spawn_edge_layer)
            .add_systems(
                Update,
                graph_input
                    .before(selection::pointer_events)
                    .in_set(super::CanvasSet),
            )
            .add_systems(
                Update,
                (apply_pending_links, sync_edges, draw_graph_chrome)
                    .chain()
                    .in_set(super::CanvasLateSet),
            );
    }
}

fn spawn_edge_layer(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<ColorMaterial>>,
) {
    let mesh = meshes.add(empty_mesh());
    let material = materials.add(ColorMaterial {
        color: Color::WHITE,
        ..default()
    });
    let entity = commands
        .spawn((
            EdgeLayer,
            Mesh2d(mesh),
            MeshMaterial2d(material),
            Transform::from_xyz(0.0, 0.0, LINE_Z),
            Visibility::Hidden,
        ))
        .id();
    commands.insert_resource(EdgeLayerState { entity, stamp: 0 });
}

/// Add `other` to both cards. Self-links and duplicates are ignored.
pub fn connect_cards(q: &mut NodeQ, a: Uuid, b: Uuid) -> bool {
    if a == b {
        return false;
    }
    let mut found_a = false;
    let mut found_b = false;
    for (_, _, _, node) in q.iter() {
        if let Some(card) = node.kind.card() {
            if card.key == a {
                found_a = true;
            }
            if card.key == b {
                found_b = true;
            }
        }
    }
    if !found_a || !found_b {
        return false;
    }
    let mut changed = false;
    for (_, _, _, mut node) in q.iter_mut() {
        let Some(card) = node.kind.card_mut() else {
            continue;
        };
        let other = if card.key == a {
            b
        } else if card.key == b {
            a
        } else {
            continue;
        };
        if !card.edges.contains(&other) {
            card.edges.push(other);
            card.edges.sort();
            changed = true;
        }
    }
    changed
}

pub fn disconnect_cards(q: &mut NodeQ, a: Uuid, b: Uuid) -> bool {
    let mut changed = false;
    for (_, _, _, mut node) in q.iter_mut() {
        let Some(card) = node.kind.card_mut() else {
            continue;
        };
        let other = if card.key == a {
            b
        } else if card.key == b {
            a
        } else {
            continue;
        };
        let before = card.edges.len();
        card.edges.retain(|edge| *edge != other);
        changed |= card.edges.len() != before;
    }
    changed
}

pub fn snapshot_edges(q: &NodeQ, keys: &[Uuid]) -> Vec<(Uuid, Vec<Uuid>)> {
    let mut out = Vec::new();
    for (_, _, _, node) in q.iter() {
        if let Some(card) = node.kind.card()
            && keys.contains(&card.key)
        {
            out.push((card.key, card.edges.clone()));
        }
    }
    out
}

pub fn edge_changes(before: &[(Uuid, Vec<Uuid>)], q: &NodeQ) -> Vec<CardEdgeChange> {
    let mut items = Vec::new();
    for (key, prev) in before {
        let now = q
            .iter()
            .find_map(|(_, _, _, node)| {
                node.kind
                    .card()
                    .filter(|card| card.key == *key)
                    .map(|card| card.edges.clone())
            })
            .unwrap_or_default();
        if &now != prev {
            items.push(CardEdgeChange {
                key: *key,
                before: prev.clone(),
                after: now,
            });
        }
    }
    items
}

fn card_key_of(q: &NodeQ, entity: Entity) -> Option<Uuid> {
    q.get(entity)
        .ok()
        .and_then(|(_, _, _, node)| node.kind.card().map(|card| card.key))
}

fn find_card(cards: &CardQ, key: Uuid) -> Option<(Entity, Pose, u8)> {
    for (entity, tf, node) in cards.iter() {
        if let Some(card) = node.kind.card()
            && card.key == key
        {
            let color = match &node.kind {
                super::node::NodeKind::Text(text) => text.color,
                _ => 15,
            };
            return Some((entity, current_pose(tf, node), color));
        }
    }
    None
}

/// Point where a line toward `toward` meets the card rectangle.
pub fn line_anchor(pose: &Pose, toward: Vec2) -> Vec2 {
    let dir = toward - pose.center;
    if dir.length_squared() <= 1e-8 {
        return pose.center;
    }
    let local = hit::rot2(-pose.rot) * dir;
    let local_dir = local.normalize_or_zero();
    let hx = pose.size.x * 0.5;
    let hy = pose.size.y * 0.5;
    let tx = if local_dir.x.abs() > 1e-6 {
        hx / local_dir.x.abs()
    } else {
        f32::INFINITY
    };
    let ty = if local_dir.y.abs() > 1e-6 {
        hy / local_dir.y.abs()
    } else {
        f32::INFINITY
    };
    pose.center + hit::rot2(pose.rot) * (local_dir * tx.min(ty))
}

fn handle_points(pose: &Pose, wpp: f32) -> [Vec2; 4] {
    let gap = HANDLE_GAP_PX * wpp;
    [
        edge_world(pose, 0) + hit::rot2(pose.rot) * Vec2::new(0.0, gap),
        edge_world(pose, 1) + hit::rot2(pose.rot) * Vec2::new(gap, 0.0),
        edge_world(pose, 2) + hit::rot2(pose.rot) * Vec2::new(0.0, -gap),
        edge_world(pose, 3) + hit::rot2(pose.rot) * Vec2::new(-gap, 0.0),
    ]
}

fn hit_handle(cursor: Vec2, pose: &Pose, wpp: f32) -> bool {
    let radius = HANDLE_HIT_PX * wpp;
    handle_points(pose, wpp)
        .iter()
        .any(|point| cursor.distance(*point) <= radius)
}

fn dist_to_segment(p: Vec2, a: Vec2, b: Vec2) -> f32 {
    let ab = b - a;
    let len2 = ab.length_squared();
    if len2 <= 1e-12 {
        return p.distance(a);
    }
    let t = ((p - a).dot(ab) / len2).clamp(0.0, 1.0);
    p.distance(a + ab * t)
}

fn each_edge(cards_q: &CardQ, keep: &impl Fn(Entity) -> bool) -> Vec<(EdgeId, Vec2, Vec2, u8, u8)> {
    let mut cards: HashMap<Uuid, (Vec2, u8)> = HashMap::new();
    let mut links: Vec<(Uuid, Uuid)> = Vec::new();
    for (entity, tf, node) in cards_q.iter() {
        if !keep(entity) {
            continue;
        }
        let Some(card) = node.kind.card() else {
            continue;
        };
        let color = match &node.kind {
            super::node::NodeKind::Text(text) => text.color,
            _ => 15,
        };
        cards.insert(card.key, (tf.translation.truncate(), color));
        for edge in &card.edges {
            links.push((card.key, *edge));
        }
    }
    let mut seen = HashMap::new();
    let mut out = Vec::new();
    for (a, b) in links {
        let id = EdgeId::new(a, b);
        if seen.insert(id, ()).is_some() {
            continue;
        }
        let (Some(&(pa, ca)), Some(&(pb, cb))) = (cards.get(&id.a), cards.get(&id.b)) else {
            continue;
        };
        out.push((id, pa, pb, ca, cb));
    }
    out
}

fn hit_edge(
    cursor: Vec2,
    wpp: f32,
    cards: &CardQ,
    keep: &impl Fn(Entity) -> bool,
) -> Option<(EdgeId, Vec2, Vec2)> {
    let slop = LINE_HIT_PX * wpp;
    let mut best: Option<(f32, EdgeId, Vec2, Vec2)> = None;
    for (id, a, b, _, _) in each_edge(cards, keep) {
        let d = dist_to_segment(cursor, a, b);
        if d <= slop && best.map_or(true, |(bd, ..)| d < bd) {
            best = Some((d, id, a, b));
        }
    }
    best.map(|(_, id, a, b)| (id, a, b))
}

#[allow(clippy::too_many_arguments)]
fn graph_input(
    pointer: Res<Pointer>,
    keys: Res<ButtonInput<KeyCode>>,
    camera: Single<(&Camera, &GlobalTransform)>,
    mut contexts: bevy_egui::EguiContexts,
    tool: Res<DrawTool>,
    tabs: Res<Tabs>,
    mut graph: ResMut<GraphUi>,
    mut interaction: ResMut<Interaction>,
    mut selection: ResMut<Selection>,
    mut undo: ResMut<UndoStack>,
    mut commands: Commands,
    mut zc: ResMut<ZCounter>,
    mut text_edit: ResMut<TextEdit>,
    q_own: Query<(Entity, &TabOwner), Without<InactiveTab>>,
    mut qs: ParamSet<(NodeQ, CardQ)>,
) {
    if tool.tool != super::draw::Tool::Select && !pointer.is_touch {
        return;
    }
    if pointer.is_touch && pointer.touch_pan {
        return;
    }
    if egui_pointer_busy(&mut contexts) && graph.drag.is_none() {
        return;
    }
    if !pointer.is_touch && keys.pressed(KeyCode::Space) && graph.drag.is_none() {
        return;
    }
    // Image-only boards have no GraphCard entities, so skip the rest.
    if qs.p1().is_empty() && graph.drag.is_none() && graph.selected.is_none() {
        graph.hover = None;
        return;
    }

    let (camera, cam_tf) = *camera;
    let Some(screen) = pointer.screen else {
        return;
    };
    let Ok(world) = camera.viewport_to_world_2d(cam_tf, screen) else {
        return;
    };
    let wpp = camera::world_per_logical_px(camera, cam_tf).unwrap_or(1.0) as f32;
    graph.cursor = world;
    let keep = selection::owner_filter(tabs.active_id(), &q_own);

    {
        let cards = qs.p1();
        graph.hover = pick_card_or_handle(world, wpp, &cards, &keep);

        if pointer.just_pressed {
            if let Some(drag) = start_drag(world, wpp, &graph, &selection, &cards, &keep) {
                graph.drag = Some(drag);
                graph.selected = match drag {
                    ConnectDrag::Rewire { edge, .. } => Some(edge),
                    ConnectDrag::Fresh { .. } => graph.selected,
                };
                selection.clear();
                *interaction = Interaction::Connect;
                return;
            }
            if let Some((edge, _, _)) = hit_edge(world, wpp, &cards, &keep) {
                // A card under the cursor wins so a line ending at a card can
                // still be grabbed by the card body.
                if graph.hover.is_none() {
                    graph.selected = Some(edge);
                    selection.clear();
                    *interaction = Interaction::Connect;
                    return;
                }
            } else {
                graph.selected = None;
            }
        }
    }

    if graph.drag.is_some() {
        *interaction = Interaction::Connect;
    }

    if pointer.just_released {
        if let Some(drag) = graph.drag.take() {
            let mut q = qs.p0();
            finish_drag(
                drag,
                world,
                &keep,
                &tabs,
                &mut q,
                &mut commands,
                &mut zc,
                &mut undo,
                &mut selection,
                &mut text_edit,
                &tool,
            );
            *interaction = Interaction::Idle;
        } else if matches!(*interaction, Interaction::Connect) {
            *interaction = Interaction::Idle;
        }
    }
}

fn start_drag(
    world: Vec2,
    wpp: f32,
    graph: &GraphUi,
    selection: &Selection,
    cards: &CardQ,
    keep: &impl Fn(Entity) -> bool,
) -> Option<ConnectDrag> {
    // Handles on the hovered or selected card.
    let mut candidates: Vec<Entity> = selection.nodes.clone();
    if let Some(hover) = graph.hover
        && !candidates.contains(&hover)
    {
        candidates.push(hover);
    }
    for entity in candidates {
        if !keep(entity) {
            continue;
        }
        let Ok((_, tf, node)) = cards.get(entity) else {
            continue;
        };
        let Some(card) = node.kind.card() else {
            continue;
        };
        if hit_handle(world, &current_pose(tf, node), wpp) {
            return Some(ConnectDrag::Fresh { from: card.key });
        }
    }
    // Ends of the selected line.
    if let Some(edge) = graph.selected
        && let (Some((_, pa, _)), Some((_, pb, _))) =
            (find_card(cards, edge.a), find_card(cards, edge.b))
    {
        let radius = HANDLE_HIT_PX * wpp;
        // Only the line ends, so a press on the card body still moves the card.
        let a_end = line_anchor(&pa, pb.center);
        let b_end = line_anchor(&pb, pa.center);
        if world.distance(a_end) <= radius {
            return Some(ConnectDrag::Rewire {
                edge,
                fixed: edge.b,
            });
        }
        if world.distance(b_end) <= radius {
            return Some(ConnectDrag::Rewire {
                edge,
                fixed: edge.a,
            });
        }
    }
    None
}

fn pick_card_or_handle(
    world: Vec2,
    wpp: f32,
    cards: &CardQ,
    keep: &impl Fn(Entity) -> bool,
) -> Option<Entity> {
    if let Some(entity) = pick_card_in(world, cards, keep) {
        return Some(entity);
    }
    let mut best: Option<(f32, Entity)> = None;
    for (entity, tf, node) in cards.iter() {
        if !keep(entity) || node.kind.card().is_none() {
            continue;
        }
        let pose = current_pose(tf, node);
        if hit_handle(world, &pose, wpp) {
            let z = tf.translation.z;
            if best.map_or(true, |(bz, _)| z >= bz) {
                best = Some((z, entity));
            }
        }
    }
    best.map(|(_, entity)| entity)
}

fn pick_card_in(world: Vec2, cards: &CardQ, keep: &impl Fn(Entity) -> bool) -> Option<Entity> {
    let mut best: Option<(f32, Entity)> = None;
    for (entity, tf, node) in cards.iter() {
        if !keep(entity) || node.kind.card().is_none() {
            continue;
        }
        if hit::point_inside(world, &current_pose(tf, node)) {
            let z = tf.translation.z;
            if best.map_or(true, |(bz, _)| z >= bz) {
                best = Some((z, entity));
            }
        }
    }
    best.map(|(_, entity)| entity)
}

fn pick_card(world: Vec2, q: &NodeQ, keep: &impl Fn(Entity) -> bool) -> Option<Entity> {
    let mut best: Option<(f32, Entity)> = None;
    for (entity, tf, _, node) in q.iter() {
        if !keep(entity) || node.kind.card().is_none() {
            continue;
        }
        if hit::point_inside(world, &current_pose(tf, node)) {
            let z = tf.translation.z;
            if best.map_or(true, |(bz, _)| z >= bz) {
                best = Some((z, entity));
            }
        }
    }
    best.map(|(_, entity)| entity)
}

#[allow(clippy::too_many_arguments)]
fn finish_drag(
    drag: ConnectDrag,
    world: Vec2,
    keep: &impl Fn(Entity) -> bool,
    tabs: &Tabs,
    q: &mut NodeQ,
    commands: &mut Commands,
    zc: &mut ZCounter,
    undo: &mut UndoStack,
    selection: &mut Selection,
    text_edit: &mut TextEdit,
    tool: &DrawTool,
) {
    let target = pick_card(world, q, keep).and_then(|entity| card_key_of(q, entity));
    match drag {
        ConnectDrag::Fresh { from } => {
            if let Some(to) = target {
                let before = snapshot_edges(q, &[from, to]);
                if connect_cards(q, from, to) {
                    let items = edge_changes(&before, q);
                    if !items.is_empty() {
                        undo.push(UndoEntry::CardEdges { items });
                    }
                }
                return;
            }
            let tab_id = tabs.active_id().unwrap_or(0);
            let entity = text::create_card(
                commands,
                zc,
                undo,
                tab_id,
                world,
                tool.color,
                text_edit,
            );
            selection.nodes = vec![entity];
            // The new card is not queryable until commands apply. Record the
            // pending link; `apply_pending_links` finishes it next frame.
            commands.insert_resource(PendingLink {
                from,
                to_entity: entity,
            });
        }
        ConnectDrag::Rewire { edge, fixed } => {
            let moving = if edge.a == fixed { edge.b } else { edge.a };
            let before = snapshot_edges(q, &[edge.a, edge.b, target.unwrap_or(fixed)]);
            disconnect_cards(q, edge.a, edge.b);
            if let Some(to) = target
                && to != fixed
            {
                connect_cards(q, fixed, to);
            }
            let items = edge_changes(&before, q);
            if !items.is_empty() {
                undo.push(UndoEntry::CardEdges { items });
            }
            let _ = moving;
        }
    }
}

/// Link created by dropping a fresh connection on empty canvas. The new card
/// entity is not in the query until the next frame.
#[derive(Resource)]
struct PendingLink {
    from: Uuid,
    to_entity: Entity,
}

fn apply_pending_links(
    mut commands: Commands,
    pending: Option<Res<PendingLink>>,
    mut undo: ResMut<UndoStack>,
    mut q: NodeQ,
) {
    let Some(pending) = pending else {
        return;
    };
    let Some(to) = card_key_of(&q, pending.to_entity) else {
        return;
    };
    let from = pending.from;
    commands.remove_resource::<PendingLink>();
    let before = snapshot_edges(&q, &[from, to]);
    if connect_cards(&mut q, from, to) {
        let items = edge_changes(&before, &q);
        if !items.is_empty() {
            // The card add is already on the undo stack; fold the link into
            // the same step by pushing after it. Two undos would split them,
            // so merge into the Added entry when it is the card we just made.
            if let Some(UndoEntry::Added { items: records }) = undo.past.last_mut()
                && records.iter().any(|record| record.entity == pending.to_entity)
            {
                for change in &items {
                    for record in records.iter_mut() {
                        if let super::undo::NodeData::Text {
                            card: Some(card), ..
                        } = &mut record.data
                            && card.key == change.key
                        {
                            card.edges = change.after.clone();
                        }
                    }
                }
            } else {
                undo.push(UndoEntry::CardEdges { items });
            }
        }
    }
}

pub fn delete_selected_edge(graph: &mut GraphUi, undo: &mut UndoStack, q: &mut NodeQ) -> bool {
    let Some(edge) = graph.selected.take() else {
        return false;
    };
    let before = snapshot_edges(q, &[edge.a, edge.b]);
    if disconnect_cards(q, edge.a, edge.b) {
        let items = edge_changes(&before, q);
        if !items.is_empty() {
            undo.push(UndoEntry::CardEdges { items });
        }
    }
    true
}

fn sync_edges(
    mut meshes: ResMut<Assets<Mesh>>,
    mut state: ResMut<EdgeLayerState>,
    view: Res<View>,
    tabs: Res<Tabs>,
    q_own: Query<(Entity, &TabOwner), Without<InactiveTab>>,
    cards: Query<(Entity, &Transform, &CanvasNode), (With<GraphCard>, Without<InactiveTab>)>,
    mut layer: Query<(&Mesh2d, &mut Visibility), With<EdgeLayer>>,
) {
    let keep = |entity: Entity| {
        tabs.active_id().map_or(true, |id| {
            q_own.get(entity).map(|(_, owner)| owner.0 == id).unwrap_or(false)
        })
    };
    let mut stamp = 0xcbf29ce484222325u64;
    let mut edges = Vec::new();
    let mut by_key: HashMap<Uuid, (Vec2, u8, Entity)> = HashMap::new();
    for (entity, tf, node) in &cards {
        if !keep(entity) {
            continue;
        }
        let Some(card) = node.kind.card() else {
            continue;
        };
        let color = match &node.kind {
            super::node::NodeKind::Text(text) => text.color,
            _ => 15,
        };
        by_key.insert(card.key, (tf.translation.truncate(), color, entity));
        stamp = hash_uuid(stamp, card.key);
        stamp = hash_f32(stamp, tf.translation.x);
        stamp = hash_f32(stamp, tf.translation.y);
        stamp = hash_byte(stamp, color);
        for edge in &card.edges {
            stamp = hash_uuid(stamp, *edge);
        }
    }
    let _ = view;
    for (key, (pos, color, _)) in &by_key {
        // Rebuild the undirected edge list from the live cards.
        let _ = (key, pos, color);
    }
    // Collect unique edges.
    let mut seen = HashMap::new();
    for (entity, _, node) in &cards {
        if !keep(entity) {
            continue;
        }
        let Some(card) = node.kind.card() else {
            continue;
        };
        for other in &card.edges {
            let id = EdgeId::new(card.key, *other);
            if seen.insert(id, ()).is_some() {
                continue;
            }
            let (Some(&(pa, ca, _)), Some(&(pb, cb, _))) = (by_key.get(&id.a), by_key.get(&id.b))
            else {
                continue;
            };
            edges.push((pa, pb, ca, cb));
        }
    }
    stamp = hash_byte(stamp, edges.len() as u8);

    let Ok((mesh, mut vis)) = layer.get_mut(state.entity) else {
        return;
    };
    if edges.is_empty() {
        if *vis != Visibility::Hidden {
            *vis = Visibility::Hidden;
        }
        state.stamp = stamp;
        return;
    }
    if *vis != Visibility::Inherited {
        *vis = Visibility::Inherited;
    }
    if state.stamp == stamp {
        return;
    }
    state.stamp = stamp;
    let (positions, colors, indices) = edge_mesh(&edges, LINE_WIDTH);
    if let Some(mut existing) = meshes.get_mut(&mesh.0) {
        *existing = triangle_mesh(&positions, &colors, &indices);
    }
}

fn edge_mesh(
    edges: &[(Vec2, Vec2, u8, u8)],
    width: f32,
) -> (Vec<[f32; 3]>, Vec<[f32; 4]>, Vec<u32>) {
    let half = width * 0.5;
    let mut positions = Vec::new();
    let mut colors = Vec::new();
    let mut indices = Vec::new();
    for &(a, b, ca, cb) in edges {
        let d = b - a;
        let len = d.length();
        if len <= 1e-4 {
            continue;
        }
        let n = Vec2::new(-d.y, d.x) / len * half;
        let base = positions.len() as u32;
        let col_a = palette::color(ca).to_srgba();
        let col_b = palette::color(cb).to_srgba();
        let rgba = |c: bevy::color::Srgba| [c.red, c.green, c.blue, 1.0];
        positions.push([a.x + n.x, a.y + n.y, 0.0]);
        positions.push([a.x - n.x, a.y - n.y, 0.0]);
        positions.push([b.x + n.x, b.y + n.y, 0.0]);
        positions.push([b.x - n.x, b.y - n.y, 0.0]);
        colors.push(rgba(col_a));
        colors.push(rgba(col_a));
        colors.push(rgba(col_b));
        colors.push(rgba(col_b));
        indices.extend_from_slice(&[base, base + 1, base + 2, base + 2, base + 1, base + 3]);
    }
    (positions, colors, indices)
}

fn draw_graph_chrome(
    mut gizmos: Gizmos,
    graph: Res<GraphUi>,
    selection: Res<Selection>,
    view: Res<View>,
    tabs: Res<Tabs>,
    q_own: Query<(Entity, &TabOwner), Without<InactiveTab>>,
    q: Query<(Entity, &Transform, &CanvasNode), (With<GraphCard>, Without<InactiveTab>)>,
) {
    let wpp = view.scale() as f32;
    let keep = |entity: Entity| {
        tabs.active_id().map_or(true, |id| {
            q_own.get(entity).map(|(_, owner)| owner.0 == id).unwrap_or(false)
        })
    };
    let mut shown = selection.nodes.clone();
    if let Some(hover) = graph.hover
        && !shown.contains(&hover)
    {
        shown.push(hover);
    }
    for entity in shown {
        let Ok((_, tf, node)) = q.get(entity) else {
            continue;
        };
        if !keep(entity) {
            continue;
        }
        let pose = current_pose(tf, node);
        let iso = Isometry2d::new(pose.center, Rot2::radians(pose.rot));
        let color = match &node.kind {
            super::node::NodeKind::Text(text) => palette::color(text.color),
            _ => Color::WHITE,
        };
        gizmos.rect_2d(iso, pose.size, color);
        let radius = 4.5 * wpp;
        for point in handle_points(&pose, wpp) {
            gizmos.circle_2d(Isometry2d::from_translation(point), radius, color);
        }
    }

    if let Some(edge) = graph.selected {
        let mut ends = None;
        for (_, tf, node) in &q {
            if let Some(card) = node.kind.card()
                && (card.key == edge.a || card.key == edge.b)
            {
                let p = tf.translation.truncate();
                ends = Some(match ends {
                    None => (p, None),
                    Some((a, _)) => (a, Some(p)),
                });
            }
        }
        if let Some((a, Some(b))) = ends {
            gizmos.line_2d(a, b, Color::srgb(1.0, 0.85, 0.3));
        }
    }

    if let Some(drag) = graph.drag {
        let start = match drag {
            ConnectDrag::Fresh { from } => find_pose(&q, from),
            ConnectDrag::Rewire { fixed, .. } => find_pose(&q, fixed),
        };
        if let Some(start) = start {
            gizmos.line_2d(start, graph.cursor, Color::srgb(0.95, 0.95, 0.95));
        }
    }
}

fn find_pose(
    q: &Query<(Entity, &Transform, &CanvasNode), (With<GraphCard>, Without<InactiveTab>)>,
    key: Uuid,
) -> Option<Vec2> {
    for (_, tf, node) in q.iter() {
        if node.kind.card().is_some_and(|card| card.key == key) {
            return Some(tf.translation.truncate());
        }
    }
    None
}

fn empty_mesh() -> Mesh {
    triangle_mesh(&[[0.0, 0.0, 0.0]; 3], &[[1.0, 1.0, 1.0, 0.0]; 3], &[])
}

fn triangle_mesh(positions: &[[f32; 3]], colors: &[[f32; 4]], indices: &[u32]) -> Mesh {
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::RENDER_WORLD,
    );
    let n = positions.len();
    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions.to_vec());
    mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, vec![[0.0, 0.0, 1.0]; n]);
    mesh.insert_attribute(Mesh::ATTRIBUTE_UV_0, vec![[0.0, 0.0]; n]);
    mesh.insert_attribute(Mesh::ATTRIBUTE_COLOR, colors.to_vec());
    mesh.insert_indices(Indices::U32(indices.to_vec()));
    mesh
}

fn hash_byte(mut h: u64, b: u8) -> u64 {
    h ^= b as u64;
    h.wrapping_mul(0x100000001b3)
}

fn hash_f32(h: u64, v: f32) -> u64 {
    let mut h = h;
    for b in v.to_le_bytes() {
        h = hash_byte(h, b);
    }
    h
}

fn hash_uuid(mut h: u64, id: Uuid) -> u64 {
    for b in id.as_bytes() {
        h = hash_byte(h, *b);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::{EdgeId, dist_to_segment};
    use bevy::prelude::Vec2;
    use uuid::Uuid;

    #[test]
    fn edge_ids_ignore_direction() {
        let a = Uuid::now_v7();
        let b = Uuid::now_v7();
        assert_eq!(EdgeId::new(a, b), EdgeId::new(b, a));
    }

    #[test]
    fn segment_distance_hits_the_middle() {
        let d = dist_to_segment(Vec2::new(5.0, 1.0), Vec2::ZERO, Vec2::new(10.0, 0.0));
        assert!((d - 1.0).abs() < 1e-4);
    }
}
