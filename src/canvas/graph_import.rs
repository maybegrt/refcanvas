//! Paste a Power / Effect / Notes table as a starting skill tree.
//!
//! Spreadsheet copies are tab-separated. Each distinct Power becomes a hub,
//! each row becomes a card linked to its hub, and "cross with X" notes add a
//! link from that card to the named hub.

use bevy::prelude::*;
use uuid::Uuid;

use super::manipulate::ZCounter;
use super::node::{Card, Pose};
use super::selection::Selection;
use super::text::{self, CARD_WIDTH, HUB_WIDTH, estimated_card_size};
use super::undo::{NodeRecord, UndoEntry, UndoStack};
use crate::project::tabs::Tabs;

#[derive(Resource, Default)]
pub struct PendingTable {
    pub text: Option<String>,
    pub at: Vec2,
}

pub fn apply_pending_table(
    mut pending: ResMut<PendingTable>,
    mut commands: Commands,
    mut zc: ResMut<ZCounter>,
    mut undo: ResMut<UndoStack>,
    mut selection: ResMut<Selection>,
    tabs: Res<Tabs>,
) {
    let Some(text) = pending.text.take() else {
        return;
    };
    let Some(rows) = parse_table(&text) else {
        return;
    };
    let placed = layout_table(&rows, pending.at);
    let tab_id = tabs.active_id().unwrap_or(0);
    let entities = spawn_layout(&mut commands, &mut zc, &mut undo, tab_id, placed);
    if !entities.is_empty() {
        selection.nodes = entities;
    }
}

const CARD_GAP: f32 = 28.0;
const CLUSTER_GAP: f32 = 80.0;
const COLS: usize = 2;

/// Branch colors, skipping black and the dark primaries that vanish on the
/// dark canvas.
const BRANCH_COLORS: [u8; 6] = [9, 10, 11, 12, 13, 14];

#[derive(Clone, Debug, PartialEq)]
pub struct TableRow {
    pub power: String,
    pub effect: String,
    pub notes: String,
}

#[derive(Clone, Debug)]
pub struct PlacedCard {
    pub body: String,
    pub color: u8,
    pub pose: Pose,
    pub card: Card,
    pub hub: bool,
}

/// True when clipboard text looks like a skill table rather than a URL or a
/// sentence. Checked before image paste because spreadsheets often copy both.
pub fn looks_like_table(text: &str) -> bool {
    parse_table(text).is_some_and(|rows| rows.len() >= 2)
}

pub fn parse_table(text: &str) -> Option<Vec<TableRow>> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let cols = split_row(line)?;
        if cols.len() < 2 {
            return None;
        }
        rows.push(TableRow {
            power: cols[0].trim().to_string(),
            effect: cols[1].trim().to_string(),
            notes: cols.get(2).map(|s| s.trim().to_string()).unwrap_or_default(),
        });
    }
    if rows.is_empty() {
        return None;
    }
    if is_header(&rows[0]) {
        rows.remove(0);
    }
    if rows.len() < 2 || rows.iter().any(|row| row.power.is_empty() || row.effect.is_empty()) {
        return None;
    }
    // A table needs more than one power or several rows of the same power.
    let powers = unique_powers(&rows);
    if powers.is_empty() {
        return None;
    }
    Some(rows)
}

fn split_row(line: &str) -> Option<Vec<&str>> {
    if line.contains('\t') {
        return Some(line.split('\t').collect());
    }
    None
}

fn is_header(row: &TableRow) -> bool {
    let p = row.power.to_ascii_lowercase();
    let e = row.effect.to_ascii_lowercase();
    p == "power" || e == "effect" || row.notes.eq_ignore_ascii_case("notes")
}

fn unique_powers(rows: &[TableRow]) -> Vec<String> {
    let mut powers = Vec::new();
    for row in rows {
        let name = row.power.trim();
        if !powers
            .iter()
            .any(|known: &String| known.eq_ignore_ascii_case(name))
        {
            powers.push(name.to_string());
        }
    }
    powers
}

/// Build hubs, cards and connections, laid out so the axis-aligned boxes do
/// not overlap. `origin` is the top-left of the whole tree.
pub fn layout_table(rows: &[TableRow], origin: Vec2) -> Vec<PlacedCard> {
    let powers = unique_powers(rows);
    let mut keys: Vec<Uuid> = powers.iter().map(|_| Uuid::now_v7()).collect();
    let mut placed = Vec::new();
    let mut cursor_x = origin.x;

    for (index, power) in powers.iter().enumerate() {
        let color = BRANCH_COLORS[index % BRANCH_COLORS.len()];
        let members: Vec<&TableRow> = rows
            .iter()
            .filter(|row| row.power.eq_ignore_ascii_case(power))
            .collect();
        let cols = COLS.min(members.len().max(1));
        let cluster_w = cols as f32 * CARD_WIDTH + (cols.saturating_sub(1) as f32) * CARD_GAP;
        let hub_key = keys[index];
        let hub_size = estimated_card_size(power, true);

        let hub_center = Vec2::new(
            cursor_x + cluster_w * 0.5,
            origin.y - hub_size.y * 0.5,
        );
        placed.push(PlacedCard {
            body: power.clone(),
            color,
            pose: Pose {
                center: hub_center,
                size: hub_size,
                rot: 0.0,
            },
            card: Card {
                key: hub_key,
                edges: Vec::new(),
            },
            hub: true,
        });

        let mut bodies: Vec<(String, Vec2)> = Vec::new();
        for row in &members {
            let mut body = row.effect.clone();
            if !row.notes.is_empty() {
                body.push('\n');
                body.push_str(&row.notes);
            }
            let size = estimated_card_size(&body, false);
            bodies.push((body, size));
        }
        let mut row_heights = Vec::new();
        for chunk in bodies.chunks(cols) {
            row_heights.push(chunk.iter().map(|(_, size)| size.y).fold(0.0, f32::max));
        }

        for (i, row) in members.iter().enumerate() {
            let col = i % cols;
            let row_i = i / cols;
            let key = Uuid::now_v7();
            keys.push(key);
            let (body, size) = bodies[i].clone();
            let mut row_top = origin.y - hub_size.y - CARD_GAP;
            for height in row_heights.iter().take(row_i) {
                row_top -= *height + CARD_GAP;
            }
            let center = Vec2::new(
                cursor_x + CARD_WIDTH * 0.5 + col as f32 * (CARD_WIDTH + CARD_GAP),
                row_top - row_heights[row_i] * 0.5,
            );
            let mut edges = vec![hub_key];
            for cross in cross_targets(&row.notes, &powers) {
                if let Some(target) = powers
                    .iter()
                    .position(|known| known.eq_ignore_ascii_case(&cross))
                {
                    let hub = placed
                        .iter()
                        .find(|card| card.hub && card.body.eq_ignore_ascii_case(&powers[target]))
                        .map(|card| card.card.key);
                    // The target hub may not be placed yet. Resolve after the
                    // loop from the power index stored temporarily... hubs
                    // already placed have keys; later hubs are in `keys`.
                    let hub = hub.unwrap_or(keys[target]);
                    if hub != hub_key && !edges.contains(&hub) {
                        edges.push(hub);
                    }
                }
            }
            placed.push(PlacedCard {
                body,
                color,
                pose: Pose {
                    center,
                    size,
                    rot: 0.0,
                },
                card: Card { key, edges },
                hub: false,
            });
        }
        cursor_x += cluster_w.max(HUB_WIDTH) + CLUSTER_GAP;
    }

    // Mirror every link onto the other card.
    let links: Vec<(Uuid, Uuid)> = placed
        .iter()
        .flat_map(|card| card.card.edges.iter().map(|edge| (card.card.key, *edge)))
        .collect();
    for (a, b) in links {
        if let Some(card) = placed.iter_mut().find(|card| card.card.key == b)
            && !card.card.edges.contains(&a)
        {
            card.card.edges.push(a);
        }
    }
    for card in &mut placed {
        card.card.edges.sort();
        card.card.edges.dedup();
    }
    placed
}

fn cross_targets(notes: &str, powers: &[String]) -> Vec<String> {
    let lower = notes.to_ascii_lowercase();
    let Some(at) = lower.find("cross") else {
        return Vec::new();
    };
    let tail = &lower[at + "cross".len()..];
    let mut found = Vec::new();
    for token in tail.split(|c: char| !c.is_ascii_alphabetic()) {
        if token.len() < 3 || matches!(token, "with" | "and" | "the" | "for") {
            continue;
        }
        if let Some(power) = nearest_power(token, powers)
            && !found.iter().any(|known| known == &power)
        {
            found.push(power);
        }
    }
    found
}

fn nearest_power(token: &str, powers: &[String]) -> Option<String> {
    let mut best: Option<(usize, &String)> = None;
    for power in powers {
        let name = power.to_ascii_lowercase();
        let dist = levenshtein(token, &name);
        let limit = if name.len() <= 4 { 1 } else { 2 };
        if dist <= limit && best.map_or(true, |(bd, _)| dist < bd) {
            best = Some((dist, power));
        }
    }
    best.map(|(_, power)| power.clone())
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

pub fn spawn_layout(
    commands: &mut Commands,
    zc: &mut ZCounter,
    undo: &mut UndoStack,
    tab_id: u64,
    placed: Vec<PlacedCard>,
) -> Vec<Entity> {
    let mut records: Vec<NodeRecord> = Vec::new();
    for item in placed {
        records.push(text::spawn_card_record(
            commands,
            zc,
            tab_id,
            item.body,
            item.color,
            item.pose,
            item.card,
        ));
    }
    let entities = records.iter().map(|record| record.entity).collect();
    if !records.is_empty() {
        undo.push(UndoEntry::Added { items: records });
    }
    entities
}

/// Axis-aligned overlap test used by the layout tests.
#[cfg(test)]
fn boxes_overlap(a: &Pose, b: &Pose) -> bool {
    let ah = a.size * 0.5;
    let bh = b.size * 0.5;
    (a.center.x - b.center.x).abs() < ah.x + bh.x - 0.5
        && (a.center.y - b.center.y).abs() < ah.y + bh.y - 0.5
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "Power\tEffect\tNotes
Bones\tStepping over bones gives temporary boost to movement\taffects pathing to keep moving fast
Bones\tThrow a bone 2/5/10m/Real Far\tdogs follow bone, interactivity pulls a lever etc in the level
Bones\tsummon bone walls to block enemies from advancing at you\t
Bones\tbone armor. Up to 3 / 6 leftover bones automatically orbit around you as you walk, gently repelling encroaching foes and smashing fragile crates.\tprotection from enemies that do get to you, knocks them back. could evolve to aura that on hit drains teh enemy
Bones\tAny enemy held by Bone Roots or pressed against a Bone Wall is passively drained at 35% / 65% / 100% of your LMB drain speed.\tcross to drain
Bones\t15% / 30% / 45% chance when draining or snapping a bone target to crack a 'Wishbone' for a 2.5× energy burst.\tgambling chance luck critical, boost to energy collected
Bones\tshatter bone wall as explosion. similar to summon explosion functionality. Draining your own Bone Wall or an enemy barricade shatters it outward, rooting and draining 4 / 8 adjacent enemies.\t
Bones\tSummon heavy meat-jelly cubes that roll ahead of you, flattening rubble, absorbing blood pools, and growing bigger as they roll.\t
Bones\tOver-channeling a Meat Ball bursts it in a juicy splash that blows open sealed doors and strips heavy guard armor.\t
Bones\tsplit a meat ball into several pieces that roll outwards and split further\ttrickling mutliball effect
Bones\tcreate very dense ball that pulls in closeby enemies\tgravity black hole out of spirit/meat
Bones\tTargets inside your drain radius chill and slow by 30% / 50% / 70%, keeping fleeing monks and court birds calm.\tslows down enemies from reaching the player or running away
Drain\tIncrease drian speed by 15/50/100/200%\tget more energy faster, progress through tougher levels
Drain\tHold lmb to drain instead of clicking\t
Drain\tIncrease drain range by 25/50/100/1000%\twalk less, drain more. Allows for more open level design. feels powerful at max levels
Drain\tSustained hold lmb increases the drain speed by 25/50/100% per second\treward for keeping going
Drain\tSustained hold lmb increases the drain energy by 25/50/100% per second\treward for keeping going
Drain\tReleasing LMB when a target's decay ring flashes snaps it apart instantly for +50%/+100%/+150% bonus energy.\toptional reward for timing the drain just right
Drain\tGrow a grotesque third hand in first-person view; fires a second simultaneous LMB drain beam at an adjacent target.\tsacrifice a finger to get a a new hand
Drain\tAutomatically drains up to 1 / 2 / 4 / 6 nearby targets just by walking near them—no LMB required.\tlater on progression, moves the basic lmb logic onto more powerful attacks, while automating the lesser targets
Drain\tAllows you to drain living organisms up to 2m size.\tie harvesting different types of crops in a farming game
Drain\tdrain ethereal - spirits (recycling), power auras from royals (concept), words/chans floating in the air\tauras can be drained, exhuded by higher level enemies - think shields. words and chants shields with propelling projectiles coming at you
Drain\tdrain credits as they roll. unlocks secrets vision.\toriginal idea, doesn't have to be there, but it is and that makes it all that much special
Drain\tdrain an extra 1/2/4 targets\t
Drain \tdrain in an area\t
Energy\tIncrease stored energy by 15/50/100/1000%\tget bigger upgrades, make bigger summons
Energy\tSwitching between Drain, Bone, Blood, and Spirit visibly morphs your Amulet's color/tentacles and triggers a 3s / 5s +40% drain surge.\tswitching stances/amulet power modes gives boosts to keep stance switching
Energy\tadd new sockets to the amulet\t
Energy\twear rings, etch hands\t
Movement\tIncrease walk speed by 15/50/100/200%.\t
Movement\tYou levitate as long as you have energy. Drift and glide further. Depletes energy.\tunlocks level design options, cross with energy
Movement\tYou can now walk at 50/100% of walking speed while draining\textraneous step, cross with drain
Movement\tDecaying walk. Leave a trail that decays everything within 1/3/5/10m/ for 2/3/5s\tcross with drain
Movement\tGain speed boost to your walk speed for each summon\tcross with summon
Movement\tTransport to a location with bones\tcross with bones, throw a bone to reach locations, escape danger
Movement\tPress RMB while floating to gently slam down, sending a radial drain wave that shatters props and topples nearby guards.\tgood ol slamming power move, cross with eneryg
Summon\tIncreases the number of summons you can have active 5/20/100/250\texpected of necromancer, can feel powerful at a small horder following you
Summon\tExplode your summons to clear obstacles\tcross with energy
Summon\tIncrease summon speed by 15/50/100/200%\t
Summon\tBone hounds rush nearby threats, dig up buried bones, and auto-collect loose energy/bones whenever you walk within range.\tpersonable, cross with bones, needs dog branch
Summon\tbodyguard. Following summons automatically position between you and approaching guards/jailers, bumping them back so you never get interrupted.\tfits the character of the game, prevents player from being hit
Summon\tsummons drain nearby targets for you\tcross with drain
Summon\tspirits give light, mushroom spirits emitate\tmore than a basic light probe spell, allows for exploration level design
Summon\tsummon everything within 1/2/5m radius around you\tprogress from target and hold to powerful summoner
Summon\tfuse many summons into a big bone meat golem\tlater game, cross to energy+bones
Treasure\tKing's Crown. Allows you to have a chat with death.\tfeel like a king
Treasure\tDeath's Scythe. Tear the fabric of reality.\tsuper powerful swiping, reaper
Treasure\tHourglass of Rewind. Control Time & Eternity: freely jump between all 7 castle acts or rewind/reset with full power to collect 100% robes/noir mode and drain the credits.\t
";

    #[test]
    fn sample_table_makes_six_hubs_and_forty_eight_cards() {
        let rows = parse_table(SAMPLE).expect("table");
        assert_eq!(rows.len(), 48);
        let placed = layout_table(&rows, Vec2::ZERO);
        let hubs = placed.iter().filter(|card| card.hub).count();
        assert_eq!(hubs, 6);
        assert_eq!(placed.len(), 54);
    }

    #[test]
    fn cross_notes_link_to_the_named_hub_including_the_eneryg_typo() {
        let rows = parse_table(SAMPLE).expect("table");
        let placed = layout_table(&rows, Vec2::ZERO);
        let hub = |name: &str| {
            placed
                .iter()
                .find(|card| card.hub && card.body.eq_ignore_ascii_case(name))
                .unwrap()
                .card
                .key
        };
        let energy = hub("Energy");
        let drain = hub("Drain");
        let slam = placed
            .iter()
            .find(|card| card.body.contains("slam down"))
            .unwrap();
        assert!(slam.card.edges.contains(&energy), "eneryg should match Energy");
        let drained = placed
            .iter()
            .find(|card| card.body.contains("passively drained"))
            .unwrap();
        assert!(drained.card.edges.contains(&drain));
        let golem = placed
            .iter()
            .find(|card| card.body.contains("golem"))
            .unwrap();
        assert!(golem.card.edges.contains(&energy));
        assert!(golem.card.edges.contains(&hub("Bones")));
    }

    #[test]
    fn layout_boxes_do_not_overlap() {
        let rows = parse_table(SAMPLE).expect("table");
        let placed = layout_table(&rows, Vec2::new(10.0, 20.0));
        for (i, a) in placed.iter().enumerate() {
            for b in placed.iter().skip(i + 1) {
                assert!(
                    !boxes_overlap(&a.pose, &b.pose),
                    "{} overlaps {}",
                    a.body.lines().next().unwrap_or(""),
                    b.body.lines().next().unwrap_or("")
                );
            }
        }
    }

    #[test]
    fn plain_sentences_are_not_tables() {
        assert!(!looks_like_table("https://example.com/image.png"));
        assert!(!looks_like_table("just a note"));
        assert!(looks_like_table(SAMPLE));
    }
}
