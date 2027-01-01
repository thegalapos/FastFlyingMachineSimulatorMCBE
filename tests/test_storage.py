import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

from fastflyer import Block, Flyer, FormatError, Kind, PrimedTnt


class StorageTests(unittest.TestCase):
    def make_flyer(self):
        flyer = Flyer(phase_x=7, phase_z=11, rng_state=42, push_limit=12)
        flyer.set((-17, -3, 0), Block.piston(0, sticky=True, angry=True, state=3, moving=True))
        flyer.set((18, -3, 0), Block.piston(5, moving=True))
        flyer.set((-16, -2, 0), Block(Kind.PISTON_ARM, moving=True))
        flyer.set_piston_blocks((-17, -3, 0), [(-16, -2, 0)])
        flyer.set_piston_blocks((18, -3, 0), [(-16, -2, 0)])
        return flyer

    def test_round_trip_preserves_all_requested_fields(self):
        flyer = self.make_flyer()
        original = flyer.blocks()
        raw = flyer.to_bytes()
        self.assertEqual(flyer.blocks(), original)  # saving does not move editor coordinates
        loaded = Flyer.from_bytes(raw)
        self.assertEqual(raw, loaded.to_bytes())
        self.assertEqual((loaded.phase_x, loaded.phase_z, loaded.rng_state, loaded.push_limit),
                         (7, 11, 42, 12))
        self.assertEqual(loaded.get((15, 0, 0)),
                         Block.piston(0, sticky=True, angry=True, state=3, moving=True))
        self.assertEqual(loaded.get((16, 1, 0)), Block(Kind.PISTON_ARM, moving=True))
        self.assertEqual(loaded.get_piston_blocks((15, 0, 0)), ((16, 1, 0),))
        self.assertEqual(loaded.get_piston_blocks((50, 0, 0)), ((16, 1, 0),))

    def test_moving_bit_on_every_kind(self):
        flyer = Flyer()
        for x, kind in enumerate(Kind):
            if kind == Kind.AIR:
                continue
            if kind == Kind.OBSERVER:
                block = Block.observer(2, powered=True, moving=True)
            elif kind == Kind.ROD:
                block = Block.rod(3, moving=True)
            elif kind == Kind.PISTON:
                block = Block.piston(4, moving=True)
            else:
                block = Block(kind, moving=True)
            flyer.set((x, 0, 0), block)
        loaded = Flyer.from_bytes(flyer.to_bytes())
        self.assertTrue(all(block.moving for _, block in loaded.blocks()))
        self.assertEqual(loaded.occupied_count(), 13)

    def test_boundaries_and_rng_continuation(self):
        flyer = Flyer(phase_x=15, phase_z=0)
        positions = [(-17, -17, -17), (-16, -16, -16), (-1, -1, -1),
                     (0, 0, 0), (15, 15, 15), (16, 16, 16), (31, 31, 31)]
        for pos in positions:
            flyer.set(pos, Block(Kind.HONEY, moving=True))
        self.assertEqual(flyer.next_random_u64(), 0xE220A8397B1DCDAF)
        loaded = Flyer.from_bytes(flyer.to_bytes())
        self.assertEqual(flyer.next_random_u64(), loaded.next_random_u64())
        self.assertEqual(loaded.occupied_count(), len(positions))
        self.assertEqual(loaded.to_bytes(), flyer.to_bytes())

    def test_editing_and_call_counts(self):
        flyer = Flyer()
        flyer.fill_box((-1, 0, -1), (1, 0, 1), Block(Kind.GLASS))
        self.assertEqual(flyer.operation_counts()["successful"]["fill_box"], 1)
        self.assertNotIn("set", flyer.operation_counts()["successful"])
        flyer.rotate_y()
        flyer.mirror("z")
        self.assertEqual(flyer.occupied_count(), 9)
        with self.assertRaises(TypeError):
            flyer.fill_box((0, 0, 0), (1, 1, 0), None)
        self.assertEqual(flyer.operation_counts()["failed"]["fill_box"], 1)

    def test_python_and_rust_write_identical_files(self):
        if shutil.which("cargo") is None:
            self.skipTest("Rust toolchain unavailable")
        with tempfile.TemporaryDirectory() as temp:
            source = Path(temp) / "source.flyer"
            rewritten = Path(temp) / "rewritten.flyer"
            flyer = self.make_flyer()
            flyer.set((-1, -16, -17), Block.observer(4, powered=True, moving=True))
            flyer.set((16, 16, 16), Block.rod(2, moving=True))
            flyer.save(source)
            # Zero simulation ticks exercise the Rust reader and writer without
            # depending on a separate example binary.
            subprocess.run(["cargo", "run", "--quiet", "--bin", "fastflyer-sim", "--",
                            str(source), str(rewritten), "0"], check=True,
                           cwd=Path(__file__).resolve().parents[1], capture_output=True)
            self.assertEqual(source.read_bytes(), rewritten.read_bytes())

    def test_python_and_rust_preserve_container_state_and_entities(self):
        if shutil.which("cargo") is None:
            self.skipTest("Rust toolchain unavailable")
        with tempfile.TemporaryDirectory() as temp:
            source = Path(temp) / "source.flyer"
            rewritten = Path(temp) / "rewritten.flyer"
            flyer = Flyer()
            flyer.set((0, 0, 0), Block.hopper(5))
            flyer.set((1, 0, 0), Block(Kind.CHEST))
            flyer.set((2, 0, 0), Block.dispenser(0))
            flyer.set_tnt_count((0, 0, 0), 64)
            flyer.set_tnt_count((1, 0, 0), 128)
            flyer.set_tnt_count((2, 0, 0), 3)
            flyer.add_primed_tnt((-1, 1, 0), 39)
            flyer.save(source)
            subprocess.run(["cargo", "run", "--quiet", "--bin", "fastflyer-sim", "--",
                            str(source), str(rewritten), "0"], check=True,
                           cwd=Path(__file__).resolve().parents[1], capture_output=True)
            self.assertEqual(source.read_bytes(), rewritten.read_bytes())

    def test_rust_simulator_reads_python_flyer(self):
        if shutil.which("cargo") is None:
            self.skipTest("Rust toolchain unavailable")
        with tempfile.TemporaryDirectory() as temp:
            source = Path(temp) / "source.flyer"
            result = Path(temp) / "result.flyer"
            flyer = Flyer()
            flyer.set((0, 0, 0), Block.piston(0, sticky=True))
            flyer.set((0, -1, 0), Block.rod(0))
            flyer.set((1, 0, 0), Block(Kind.SLIME))
            flyer.save(source)
            subprocess.run(["cargo", "run", "--quiet", "--bin", "fastflyer-sim", "--",
                            str(source), str(result), "2"], check=True,  # start delay
                           cwd=Path(__file__).resolve().parents[1], capture_output=True)
            loaded = Flyer.load(result)
            # Saved coordinates are normalized: original Y=-1 becomes Y=0.
            self.assertEqual(loaded.get((0, 1, 0)).state, 1)
            self.assertEqual(loaded.get((1, 1, 0)).kind, Kind.PISTON_ARM)
            self.assertTrue(loaded.get((2, 1, 0)).moving)

    def test_reject_bad_cell(self):
        with self.assertRaises(FormatError):
            Block.decode(14)

    def test_container_inventory_and_primed_tnt_round_trip(self):
        flyer = Flyer()
        hopper = (0, 0, 0)
        flyer.set(hopper, Block.hopper(5))
        flyer.set_tnt_count(hopper, 64)
        flyer.add_primed_tnt((-1, 4, 2), 39)
        loaded = Flyer.from_bytes(flyer.to_bytes())
        self.assertEqual(loaded.get_tnt_count((16, 0, 0)), 64)
        self.assertEqual(loaded.primed_tnt(), [PrimedTnt((15, 4, 2), 39)])
        self.assertEqual(loaded.to_bytes(), flyer.to_bytes())
        # The entity fuse is the final byte; old files stored up to 80.
        legacy = Flyer.from_bytes(flyer.to_bytes()[:-1] + bytes([80]))
        self.assertEqual(legacy.primed_tnt(), [PrimedTnt((15, 4, 2), 40)])
        falling = Flyer()
        falling.add_primed_tnt((0, 4, 0), 39, y_offset=0.25, vy=-0.5)
        saved = falling.to_bytes()
        self.assertEqual(saved[4], 3)
        self.assertEqual(Flyer.from_bytes(saved).primed_tnt(), [PrimedTnt((0, 0, 0), 39, 0.25, -0.5)])

        drifting = Flyer()
        drifting.add_primed_tnt((0, 4, 0), 39, vy=0.2, x_offset=0.25, vz=-0.02)
        saved = drifting.to_bytes()
        self.assertEqual(saved[4], 4)
        self.assertEqual(Flyer.from_bytes(saved).primed_tnt(),
                         [PrimedTnt((0, 0, 0), 39, vy=0.2, x_offset=0.25, vz=-0.02)])
        with self.assertRaises(ValueError):
            flyer.set_tnt_count(hopper, 321)

    def test_container_metadata_survives_rotation_and_overwriting_paste(self):
        source = Flyer()
        source.set((1, 0, 0), Block.hopper(0))
        source.set_tnt_count((1, 0, 0), 120)
        source.set((2, 0, 0), Block(Kind.CHEST))
        source.set_tnt_count((2, 0, 0), 500)
        source.rotate_y()
        self.assertEqual(source.get((0, 0, 1)), Block.hopper(4))
        self.assertEqual(source.get_tnt_count((0, 0, 1)), 120)

        destination = Flyer()
        destination.set((10, 0, 0), Block.hopper(5))
        destination.set_tnt_count((10, 0, 0), 200)
        chest = Flyer()
        chest.set((0, 0, 0), Block(Kind.CHEST))
        chest.set_tnt_count((0, 0, 0), 500)
        destination.paste(chest, (10, 0, 0))
        self.assertEqual(destination.get((10, 0, 0)), Block(Kind.CHEST))
        self.assertEqual(destination.get_tnt_count((10, 0, 0)), 500)

    def test_version_one_files_remain_readable(self):
        raw = bytearray(self.make_flyer().to_bytes())
        self.assertEqual(int.from_bytes(raw[4:6], "little"), 2)
        raw[4:6] = (1).to_bytes(2, "little")
        del raw[-2:]  # Version 1 has no container or entity sections.
        loaded = Flyer.from_bytes(raw)
        self.assertEqual(loaded.get((15, 0, 0)).kind, Kind.PISTON)
        self.assertEqual(int.from_bytes(loaded.to_bytes()[4:6], "little"), 2)

    def test_observer_timing_round_trips_as_version_six(self):
        flyer = Flyer()
        lit = Block.observer(0, True, held=True, pending=True, queued=True)
        flyer.set((0, 0, 0), lit)
        raw = flyer.to_bytes()
        self.assertEqual(int.from_bytes(raw[4:6], "little"), 6)
        self.assertEqual(Flyer.from_bytes(raw).get((0, 0, 0)), lit)
        with self.assertRaises(FormatError):
            Flyer.from_bytes(raw[:4] + (5).to_bytes(2, "little") + raw[6:])

    def test_rotation_updates_direction_and_piston_references(self):
        flyer = Flyer()
        flyer.set((1, 0, 0), Block.piston(0, moving=True))
        flyer.set_piston_blocks((1, 0, 0), [(2, 0, 0)])
        flyer.rotate_y()
        self.assertEqual(flyer.get((0, 0, 1)), Block.piston(4, moving=True))
        self.assertEqual(flyer.get_piston_blocks((0, 0, 1)), ((0, 0, 2),))
        flyer.mirror("z")
        self.assertEqual(flyer.get((0, 0, -1)), Block.piston(5, moving=True))


if __name__ == "__main__":
    unittest.main()
