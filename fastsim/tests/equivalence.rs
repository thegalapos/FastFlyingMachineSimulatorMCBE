//! Lockstep equivalence with the reference simulator: every bank flyer and
//! every regression flyer, full state compared after every tick. Diagnostics
//! are compared too, except on big flyers: tracing the reference simulator
//! takes far longer than everything else (0.6 s per tick at 13,000 blocks).
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use fastflyer::{Coord, Flyer, Kind, TickReport};
use fastsim::{clone_flyer, FastFlyer};

/// Flyers with more blocks than this are compared without diagnostics.
const MAX_TRACED_BLOCKS: usize = 300;

fn same_state(a: &Flyer, b: &Flyer) -> Result<(), String> {
    if (a.phase_x, a.phase_z, a.rng_state, a.push_limit)
        != (b.phase_x, b.phase_z, b.rng_state, b.push_limit)
    {
        return Err("header/rng differs".into());
    }
    let (ba, bb) = (a.blocks(), b.blocks());
    if ba != bb {
        return Err("blocks differ".into());
    }
    for (pos, block) in ba {
        if block.kind() == Kind::Piston && a.piston_blocks(pos) != b.piston_blocks(pos) {
            return Err(format!("piston list at {pos:?} differs"));
        }
    }
    if a.container_states() != b.container_states() || a.primed_tnt() != b.primed_tnt() {
        return Err("container or primed TNT state differs".into());
    }
    Ok(())
}

fn check(path: &Path, ticks: usize) -> Result<(), String> {
    check_flyer(&Flyer::load(path).map_err(|e| e.to_string())?, ticks)
}

#[test]
fn container_flyers_fall_back_to_reference_and_preserve_inventory() {
    let mut original = Flyer::with_defaults();
    let source = Coord::new(0, 1, 0);
    let hopper = Coord::new(0, 0, 0);
    original.set(source, fastflyer::Block::plain(Kind::Chest, false).unwrap());
    original.set(hopper, fastflyer::Block::hopper(0, false).unwrap());
    original.set(
        Coord::new(1, 0, 0),
        fastflyer::Block::plain(Kind::Chest, false).unwrap(),
    );
    original
        .set_container_state(
            source,
            fastflyer::ContainerState {
                tnt_count: 2,
                ..Default::default()
            },
        )
        .unwrap();
    original
        .add_primed_tnt(fastflyer::PrimedTnt::new(
            Coord::new(4, 0, 0),
            fastflyer::TNT_FUSE_TICKS,
        ))
        .unwrap();

    let mut reference = clone_flyer(&original);
    let mut fast = FastFlyer::from_flyer(&original);
    assert!(fast.window_size().is_none());
    assert_eq!(reference.tick().unwrap(), fast.tick().unwrap());
    same_state(&reference, &fast.to_flyer()).unwrap();
}

#[test]
fn moving_dispenser_falls_back_to_reference_and_preserves_inventory() {
    let mut original = Flyer::with_defaults();
    let piston_pos = Coord::new(0, 0, 0);
    let slime = Coord::new(1, 0, 0);
    let dispenser = Coord::new(1, 1, 0);
    original.set(
        piston_pos,
        fastflyer::Block::piston(0, false, false, 0, false).unwrap(),
    );
    original.set(
        Coord::new(0, -1, 0),
        fastflyer::Block::rod(0, false).unwrap(),
    );
    original.set(
        slime,
        fastflyer::Block::plain(Kind::Slime, false).unwrap(),
    );
    original.set(dispenser, fastflyer::Block::dispenser(0, false).unwrap());
    original
        .set_container_state(
            dispenser,
            fastflyer::ContainerState {
                tnt_count: 12,
                ..Default::default()
            },
        )
        .unwrap();

    let mut reference = clone_flyer(&original);
    let mut fast = FastFlyer::from_flyer(&original);
    assert!(fast.window_size().is_none());
    reference.tick().unwrap();
    fast.tick().unwrap();
    reference.tick().unwrap();
    fast.tick().unwrap();
    same_state(&reference, &fast.to_flyer()).unwrap();
    let moved = Coord::new(2, 1, 0);
    assert_eq!(
        fast.to_flyer().container_state(moved).tnt_count,
        12
    );
}

/// Saved bedrock20 observer timing uses legacy timing through the reference.
#[test]
fn observer_timing_flyers_fall_back_to_reference() {
    let mut original = Flyer::with_defaults();
    let lit = fastflyer::Block::observer(0, true, false)
        .unwrap()
        .with_observer_timing(true, true);
    original.set(Coord::new(0, 0, 0), lit);
    original.set(
        Coord::new(1, 0, 0),
        fastflyer::Block::observer(0, false, false).unwrap(),
    );
    let fast = FastFlyer::from_flyer(&original);
    assert!(fast.window_size().is_none());
    same_state(&original, &fast.to_flyer()).unwrap();
    check_flyer(&original, 8).unwrap();
}

#[test]
fn explosions_match_reference() {
    let mut flyer = Flyer::with_defaults();
    for x in -2..=2 {
        flyer.set(
            Coord::new(x, 0, 0),
            fastflyer::Block::plain(Kind::Slime, false).unwrap(),
        );
    }
    flyer
        .add_primed_tnt(fastflyer::PrimedTnt::new(Coord::new(0, 1, 0), 2))
        .unwrap();
    check_flyer(&flyer, 4).unwrap();
}

/// Two facing observers form a clock, and a third watches one of them. A
/// sticky piston behind the clock moves a fourth observer past a fifth.
#[test]
fn observer_chains_match_reference() {
    let observer = |d, powered| fastflyer::Block::observer(d, powered, false).unwrap();
    let mut flyer = Flyer::with_defaults();
    flyer.set(Coord::new(0, 0, 0), observer(0, true));
    flyer.set(Coord::new(1, 0, 0), observer(1, false));
    flyer.set(Coord::new(0, 1, 0), observer(2, false));
    flyer.set(
        Coord::new(-1, 0, 0),
        fastflyer::Block::piston(1, true, false, 0, false).unwrap(),
    );
    flyer.set(Coord::new(-2, 0, 0), observer(2, false));
    flyer.set(Coord::new(-3, 1, 0), observer(3, false));
    check_flyer(&flyer, 100).unwrap();
}

type TickResult = Result<TickReport, fastflyer::Error>;

/// Traced reference tick versus diagnosed fast tick.
fn traced_tick(
    reference: &mut Flyer,
    fast: &mut FastFlyer,
    tick: usize,
) -> Result<(TickResult, TickResult), String> {
    let mut trace = fastflyer::debug::TickTrace::new(reference);
    let r = reference.tick_traced(&mut trace, tick);
    let mut expected = fastsim::Diagnostics::default();
    for step in trace.steps {
        if let Some(m) = step.info.movement {
            match m.failure {
                Some(failure) => expected.failures.push(failure),
                None => {
                    expected.max_successful_action =
                        expected.max_successful_action.max(m.sources.len())
                }
            }
        }
    }
    let mut got = fastsim::Diagnostics::default();
    let f = fast.tick_diagnosed(&mut got);
    if expected.failures != got.failures
        || expected.max_successful_action != got.max_successful_action
    {
        return Err(format!("tick {tick}: diagnostics {expected:?} vs {got:?}"));
    }
    Ok((r, f))
}

fn check_flyer(original: &Flyer, ticks: usize) -> Result<(), String> {
    let original = clone_flyer(original);
    let mut reference = clone_flyer(&original);
    let mut fast = FastFlyer::from_flyer(&original);
    let traced = original.blocks().len() <= MAX_TRACED_BLOCKS;
    for tick in 1..=ticks {
        let (r, f) = if traced {
            traced_tick(&mut reference, &mut fast, tick)?
        } else {
            (reference.tick(), fast.tick())
        };
        let same = match (&r, &f) {
            (Ok(r), Ok(f)) => r == f,
            (Err(r), Err(f)) => r.to_string() == f.to_string(),
            _ => false,
        };
        if !same {
            return Err(format!("tick {tick}: {r:?} vs {f:?}"));
        }
        same_state(&reference, &fast.to_flyer()).map_err(|e| format!("tick {tick}: {e}"))?;
        if r.is_err() {
            break;
        }
    }
    Ok(())
}

fn flyers(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            flyers(&path, out);
        } else if path.extension().is_some_and(|e| e == "flyer") {
            out.push(path);
        }
    }
}

fn run(dir: &str, ticks: usize) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut paths = Vec::new();
    flyers(&root.join(dir), &mut paths);
    paths.sort();
    let (next, failures) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
    std::thread::scope(|scope| {
        for _ in 0..std::thread::available_parallelism().map_or(1, |n| n.get()) {
            scope.spawn(|| {
                while let Some(p) = paths.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if let Err(e) = check(p, ticks) {
                        failures
                            .lock()
                            .unwrap()
                            .push(format!("{}: {e}", p.display()));
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn regression_flyers_match_reference() {
    run("regressions", 400);
}

#[test]
fn bank_flyers_match_reference() {
    run("../flyers/bank", 300);
}

/// Copy of `flyer` with coordinates mapped by `map` and the facing of
/// observers, rods and pistons mapped by `dirs` (DIRECTIONS order).
fn transformed(flyer: &Flyer, map: impl Fn(Coord) -> Coord, dirs: [u16; 6]) -> Flyer {
    let mut out = Flyer::new(
        flyer.phase_x,
        flyer.phase_z,
        flyer.rng_state,
        flyer.push_limit,
    )
    .unwrap();
    let blocks = flyer.blocks();
    for &(pos, block) in &blocks {
        let mut cell = block.cell();
        if matches!(block.kind(), Kind::Observer | Kind::Rod | Kind::Piston) {
            let d = (cell >> 5) & 7;
            cell = (cell & !(7 << 5)) | (dirs[d as usize] << 5);
        }
        out.set(map(pos), fastflyer::Block::from_cell(cell).unwrap());
    }
    for &(pos, block) in &blocks {
        if block.kind() == Kind::Piston && !flyer.piston_blocks(pos).is_empty() {
            let list = flyer.piston_blocks(pos).iter().map(|&p| map(p)).collect();
            out.set_piston_blocks(map(pos), list).unwrap();
        }
    }
    out
}

/// Bank flyers travelling along -X, +-Y and +-Z exercise the window
/// relocation code on every side.
#[test]
fn transformed_bank_flyers_match_reference() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../flyers/bank");
    let names = [
        "pl3/compact_slime.flyer",
        "pl10/pulling_alternating.flyer",
        "pl12/human_tm_smol_3bps.flyer",
        "pl8/hop_pair_rod_observer.flyer",
        "pl9/human_observer_hop.flyer",
    ];
    let variants: [(&str, fn(Coord) -> Coord, [u16; 6]); 5] = [
        ("-x", |p| Coord::new(-p.x, p.y, p.z), [1, 0, 2, 3, 4, 5]),
        ("+y", |p| Coord::new(p.y, p.x, p.z), [2, 3, 0, 1, 4, 5]),
        ("-y", |p| Coord::new(p.y, -p.x, p.z), [3, 2, 0, 1, 4, 5]),
        ("+z", |p| Coord::new(p.z, p.y, p.x), [4, 5, 2, 3, 0, 1]),
        ("-z", |p| Coord::new(p.z, p.y, -p.x), [5, 4, 2, 3, 0, 1]),
    ];
    let mut failures = Vec::new();
    for name in names {
        let flyer = Flyer::load(root.join(name)).unwrap();
        for (label, map, dirs) in variants {
            if let Err(e) = check_flyer(&transformed(&flyer, map, dirs), 1500) {
                failures.push(format!("{name} {label}: {e}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{}",
        failures.join(
            "
"
        )
    );
}

/// The 80 standard RNG/phase sample cases, and push limits one below and
/// above the encoded one, on a few bank flyers.
#[test]
fn sample_cases_and_push_limits_match_reference() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../flyers/bank");
    let names = [
        "pl10/pulling_alternating.flyer",
        "pl12/human_tm_smol_3bps.flyer",
        "pl7/tm_7pl_2.5bps.flyer",
    ];
    let mut failures = Vec::new();
    for name in names {
        let base = Flyer::load(root.join(name)).unwrap();
        for rng in [0, 1, 2, 5, 42] {
            for px in [0u8, 7, 8, 15] {
                for pz in [0u8, 7, 8, 15] {
                    let mut f = clone_flyer(&base);
                    (f.rng_state, f.phase_x, f.phase_z) = (rng, px, pz);
                    if let Err(e) = check_flyer(&f, 200) {
                        failures.push(format!("{name} rng={rng} phase=({px},{pz}): {e}"));
                    }
                }
            }
        }
        for limit in [base.push_limit - 1, base.push_limit + 1] {
            let mut f = clone_flyer(&base);
            f.push_limit = limit;
            if let Err(e) = check_flyer(&f, 600) {
                failures.push(format!("{name} push_limit={limit}: {e}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
