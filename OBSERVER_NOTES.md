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

- `fastsim/` does not implement front detection, so its equivalence test
  `bank_flyers_match_reference` fails on 18 banked flyers. A mismatch does not
  by itself mean the flyer stopped flying.
- Three of those were compared over 1200 ticks:
  `pl14/observer_only_3bps` and `pl16/crossfeed_compact` fly as before;
  `pl11/eight_segments_30_11` stalls after moving 2 blocks.
- The other mismatching flyers have not been checked for flight.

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
