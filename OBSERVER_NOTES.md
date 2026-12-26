# Bedrock observer notes

## Current behavior

- A stationary observer does not watch the block in front of it.
- An observer moved by a piston becomes powered when its movement finishes, then
  the next power stage turns it off.
- The simulator's power model treats a powered observer as a hard-power source
  in its stored direction. It does not yet document or enforce the Bedrock rule
  that the strong output is only on the back.
- Placing an observer does not create a pulse.

The front-detection change in `5eedbf46` was reverted by `7eb3f92a` because it
broke six tests and stopped 24 banked flyers from flying.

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

## Likely cause of the failure

The reverted code took a start-of-tick snapshot of every stationary observer's
front block and its encoded state, then compared it with the end-of-tick state.
That makes every simulator-internal state transition look like a Bedrock block
update: piston state changes, moving flags, observer power, dispenser state, and
container state were all included.

Those extra pulses can power pistons during the next power stage, change the
flyer's timing, and create feedback in existing flying-machine designs. The
snapshot also does not model Bedrock's update scheduling or its variable delay,
so it is likely both too broad and at the wrong time.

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

## Short plan

1. Add a Bedrock-style update event at the point where the simulator commits a
   front-block change, instead of comparing all final block snapshots.
2. Keep piston-move pulses as a separate rule, and suppress placement pulses.
3. Represent the observer output as back-only, strength 15, with a two-game-tick
   pulse and an allowed longer-delay path for Bedrock timing.
4. Re-run the six broken tests and the 24 banked flyers, then add focused tests
   for front updates, placement, movement, output direction, and pulse length.
