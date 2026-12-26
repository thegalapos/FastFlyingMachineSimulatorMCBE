//! Runs one flyer under many update-order seeds and locates the first problem of each.

use crate::{label, min_x, Result};
use fastflyer::{debug::TickTrace, Block, Coord, Flyer, Kind};
use std::collections::BTreeMap;

/// The first thing that went wrong with one seed.
#[derive(Debug)]
pub struct Problem {
    pub tick: usize,
    pub what: String,
    pub blocks: Vec<Coord>,
}

/// Block counts per kind. Piston arms come and go in normal operation.
fn counts(blocks: impl IntoIterator<Item = Block>) -> [usize; 16] {
    let mut counts = [0; 16];
    for block in blocks {
        if block.kind() != Kind::PistonArm {
            counts[block.kind() as usize] += 1;
        }
    }
    counts
}

fn fast_counts(fast: &fastsim::FastFlyer) -> [usize; 16] {
    let mut counts = fast.kind_counts();
    counts[Kind::PistonArm as usize] = 0;
    counts
}

/// Replays one tick step by step on the reference simulator and returns the
/// cells where blocks of a kind disappeared in the step that lowered its count.
fn lost_cells(mut flyer: Flyer, tick: usize) -> Result<Vec<(Coord, Block)>> {
    let mut world: BTreeMap<Coord, Block> = flyer.blocks().into_iter().collect();
    let mut trace = TickTrace::new(&flyer);
    flyer.tick_traced(&mut trace, tick)?;
    for step in trace.steps {
        let before = counts(world.values().copied());
        let mut changed = Vec::new();
        for change in step.changes {
            let old = match change.cell {
                Some(cell) => world.insert(change.pos, Block::from_cell(cell)?),
                None => world.remove(&change.pos),
            };
            if let Some(old) = old {
                changed.push((change.pos, old));
            }
        }
        let after = counts(world.values().copied());
        let lost: Vec<_> = changed
            .into_iter()
            .filter(|&(pos, old)| {
                let kind = old.kind() as usize;
                after[kind] < before[kind] && world.get(&pos).map(|b| b.kind()) != Some(old.kind())
            })
            .collect();
        if !lost.is_empty() {
            return Ok(lost);
        }
    }
    Ok(Vec::new())
}

/// `None` if the flyer runs `ticks` ticks under `seed` without a failed move,
/// lost block or stall.
pub fn stress_seed(start: &Flyer, seed: u64, ticks: usize) -> Result<Option<Problem>> {
    let mut flyer = fastsim::clone_flyer(start);
    flyer.rng_state = seed;
    let initial = counts(flyer.blocks().into_iter().map(|(_, b)| b));
    let start_x = min_x(&flyer);
    let mut fast = fastsim::FastFlyer::from_flyer(&flyer);
    let mut diag = fastsim::Diagnostics::default();
    for tick in 0..ticks {
        diag.failures.clear();
        let report = fast.tick_diagnosed(&mut diag)?;
        if !diag.failures.is_empty() || report.extension_failures > 0 {
            let what = diag.failures.first().map_or("extension failed", |f| f.1);
            return Ok(Some(Problem {
                tick,
                what: what.to_string(),
                blocks: diag.failures.iter().map(|f| f.0).collect(),
            }));
        }
        let now = fast_counts(&fast);
        if now.iter().zip(&initial).any(|(now, initial)| now < initial) {
            // Replay up to the tick before the loss to find where it happened.
            let mut replay = fastsim::FastFlyer::from_flyer(&flyer);
            for _ in 0..tick {
                replay.tick()?;
            }
            let lost = lost_cells(replay.to_flyer(), tick)?;
            let names: Vec<_> = lost
                .iter()
                .map(|(p, b)| format!("{:?} at ({}, {}, {})", b.kind(), p.x, p.y, p.z))
                .collect();
            return Ok(Some(Problem {
                tick,
                what: if names.is_empty() {
                    "block lost".to_string()
                } else {
                    format!("block lost: {}", names.join(", "))
                },
                blocks: lost.iter().map(|c| c.0).collect(),
            }));
        }
    }
    if fast.minimum_x() <= start_x {
        let end = fast.to_flyer();
        let blocks = end.blocks();
        let rear = blocks.iter().min_by_key(|(p, _)| p.x);
        return Ok(Some(Problem {
            tick: ticks - 1,
            what: format!(
                "stalled: no forward progress (rearmost block: {})",
                label(rear.map(|r| &r.1))
            ),
            blocks: rear.map(|r| r.0).into_iter().collect(),
        }));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flyer_that_never_moves_fails() {
        let mut flyer = Flyer::with_defaults();
        flyer.set(
            Coord::new(3, 0, 0),
            Block::plain(Kind::Slime, false).unwrap(),
        );
        let problem = stress_seed(&flyer, 1, 5).unwrap().unwrap();
        assert_eq!(problem.tick, 4);
        assert_eq!(problem.blocks, vec![Coord::new(3, 0, 0)]);
        assert!(problem.what.starts_with("stalled"));
    }

    #[test]
    fn a_blocked_piston_reports_its_tick_and_position() {
        let piston = Coord::new(0, 0, 0);
        let mut flyer = Flyer::with_defaults();
        flyer.set(piston, Block::piston(0, false, false, 0, false).unwrap());
        flyer.set(Coord::new(0, -1, 0), Block::rod(0, false).unwrap());
        flyer.push_limit = 0;
        flyer.set(
            Coord::new(1, 0, 0),
            Block::plain(Kind::Slime, false).unwrap(),
        );
        let problem = stress_seed(&flyer, 1, 5).unwrap().unwrap();
        assert_eq!(problem.tick, 0);
        // The simulator names the block that could not be moved.
        assert_eq!(problem.blocks, vec![Coord::new(1, 0, 0)]);
    }
}
