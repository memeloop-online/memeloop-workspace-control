import unittest

from thin_ranges import parse_thin_delta


BLOCK = 65536


def xml(body=""):
    return (
        '<superblock data_block_size="128" nr_data_blocks="0">'
        f'<diff left="7" right="8">{body}</diff></superblock>'
    )


def parse(source):
    return parse_thin_delta(source, left_id=7, right_id=8, block_size_bytes=BLOCK,
                            size_bytes=7 * BLOCK + 512)


class ThinRangesTest(unittest.TestCase):
    def test_unchanged_or_both_empty(self):
        self.assertEqual(parse(xml()), [])
        self.assertEqual(parse(xml('<same begin="0" length="8"/>')), [])

    def test_merge_adjacent_writes_but_skip_same_and_holes(self):
        self.assertEqual(parse(xml(
            '<right_only begin="0" length="1"/>'
            '<different begin="1" length="1"/>'
            '<same begin="2" length="1"/>'
            '<different begin="3" length="1"/>'
            '<right_only begin="5" length="1"/>'
            '<left_only begin="6" length="2"/>'
        )), [
            {"op": "copy", "offset": 0, "length": 2 * BLOCK},
            {"op": "copy", "offset": 3 * BLOCK, "length": BLOCK},
            {"op": "copy", "offset": 5 * BLOCK, "length": BLOCK},
            {"op": "zero", "offset": 6 * BLOCK, "length": BLOCK + 512},
        ])

    def test_reject_wrong_snapshot_geometry_or_xml(self):
        for source in (
            xml().replace('left="7" right="8"', 'left="8" right="7"'),
            xml().replace('right="8"', 'right="9"'),
            xml().replace("128", "256"),
            xml()[:-1], xml('</diff><diff left="7" right="8">'),
        ):
            with self.subTest(source=source), self.assertRaises(ValueError):
                parse(source)

    def test_reject_bad_ranges_including_same(self):
        for body in (
            '<same begin="2" length="2"/><different begin="3" length="1"/>',
            '<left_only begin="5" length="1"/><same begin="1" length="1"/>',
            '<same begin="8" length="1"/>',
            '<different begin="7" length="2"/>',
            '<left_only begin="2" length="0"/>',
            '<right_only begin="-1" length="1"/>',
            '<unknown begin="0" length="1"/>',
            '<different begin="0"/>',
        ):
            with self.subTest(body=body), self.assertRaises(ValueError):
                parse(xml(body))
