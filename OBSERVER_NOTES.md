# Bedrock observer notes

## Current behavior

One simulator tick is one redstone tick (two game ticks). See "Observers" in
`SIMULATION.md` for the full rules.

- A stationary observer detects updates on the side opposite its stored
  direction, with a one-tick delay and a one-tick pulse.
- Strong output is on the back only. Power is on/off, standing for strength 15.
- An observer moved by a piston pulses when its movement finishes.
- Placing an observer does not create a pulse.
- A watching observer gives one pulse per source observer pulse.
- The longer delay of [MCPE-15793](https://bugs.mojang.com/browse/MCPE-15793)
  is not modelled.

The first attempt (`5eedbf46`, reverted by `7eb3f92a`) compared start and end
snapshots and watched the output side. The current version records update
events and watches the opposite side.

## Known impact

- `fastsim/` implements the same front detection. Its state matched
  `src/sim.rs` after every one of 4000 ticks on all 177 banked flyers.
- Screen of the 177 flyers over 4000 ticks (saved RNG seed, distance measured
  by minimum X, old rules against current): three travel a different distance.

| Flyer (`flyers/bank/`) | Blocks moved, old → current | Update that causes it | Assessment |
| --- | --- | --- | --- |
| `pl11/eight_segments_30_11` | 1091 → 2 | A block moving out of the watched cell | Probably real Bedrock behavior |
| `pl22/pull_twice_mmwmmw_ring12` | 1333 → 44 | An observer turning off | Suspected simulator timing error |
| `pl32/pulling_only_3p57` | 1428 → 6 | An observer turning off | Suspected simulator timing error |

Ignoring only the listed update in an experimental `fastsim` build restored
the old distance. Neither verdict has been checked in game.

- `pl11`: at tick 1 a piston leaves the cell watched by the observer at
  (15,1,14). Its pulse holds the piston below extended when it should retract,
  and movement stops by tick 12.
- `pl22` has a loop of four observers, and `pl32` a facing pair, which are lit
  at the same moment. They turn off together, each sees the other turn off, and
  all light again for the next power stage. The pistons they feed never see a
  gap in power. Real Bedrock observers may show an off period here.

## Bedrock target

Verify against an actual Bedrock world, but the intended behavior is:

- Detect a block update directly in front of the observer, including changes
  that Bedrock treats as block updates rather than only a changed block type.
- Emit strong redstone power, strength 15, from the back only.
- Keep the pulse on for 2 game ticks (one redstone tick).
- Aim for a 2-game-tick delay before the pulse. Bedrock can sometimes take
  longer; this is tracked as [MCPE-15793](https://bugs.mojang.com/browse/MCPE-15793).
- Pulse after the observer is moved by a piston.
- Do not pulse merely because the observer was placed.

Reference: [Minecraft Wiki - Observer](https://minecraft.wiki/w/Observer).

## In-game checks

1. Place an observer facing a solid block. Put a redstone lamp or dust only
   behind the observer. Change the front block by placing, breaking, and
   changing its state. Confirm that only the back output powers, at strength
   15, for 2 game ticks.
2. Repeat with a piston changing the front block. Record the number of game
   ticks from the change to the pulse. Repeat several times and note whether
   the delay is sometimes longer than 2 ticks.
3. Place an observer and verify that placement alone does not pulse it.
4. Put an observer on a piston, move it, and check that it pulses after the
   move completes. Test while the observer is already powered as well.
5. Test changes to a container, dispenser, piston, fluid, and air in front.
   Record which changes pulse in the exact Bedrock version used; this is the
   main remaining scope uncertainty.
6. (`pl11`) Point an observer at a block, with redstone dust behind the
   observer. Push that block sideways out of the watched cell with a piston.
   A pulse confirms the simulator; no pulse means it is wrong.
7. (`pl22`, `pl32`) Put two observers facing each other on a slime structure so
   that one piston push moves both together. Add redstone dust behind one and
   record the screen. The simulator predicts steady power after the move. Any
   regular off period means the simulator is wrong. Do not use a lamp: its
   turn-off delay can hide a short gap.
