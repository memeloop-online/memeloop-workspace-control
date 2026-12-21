"""Convert snapshot.py's default thin_delta XML into S0-to-S1 byte ranges."""

from xml.etree import ElementTree as ET


def _number(element, name):
    value = element.get(name, "")
    if not value.isascii() or not value.isdecimal():
        raise ValueError(f"missing or invalid {element.tag}.{name}")
    return int(value)


def parse_thin_delta(source, *, left_id, right_id, block_size_bytes, size_bytes):
    """Return sorted {op, offset, length} dicts or raise ValueError.

    Pass snapshot.py's xml and chunk_bytes as source and block_size_bytes.
    The target must match S0 (left); copy reads S1 (right) at the same byte
    offset. Both snapshots have size_bytes and their holes read as zero.
    """
    if left_id == right_id or any(type(i) is not int or not 0 <= i < 2**24
                                  for i in (left_id, right_id)):
        raise ValueError("expected distinct 24-bit thin IDs")
    if type(size_bytes) is not int or size_bytes <= 0 or size_bytes % 512:
        raise ValueError("invalid logical volume size")
    try:
        root = ET.fromstring(source)
    except ET.ParseError as exc:
        raise ValueError(f"invalid thin_delta XML: {exc}") from exc
    if root.tag != "superblock" or len(root) != 1 or root[0].tag != "diff":
        raise ValueError("expected a single superblock/diff")
    if root.get("flags", "0") != "0" or any(t.strip() for t in root.itertext()):
        raise ValueError("unexpected superblock flags or delta text")
    sectors = _number(root, "data_block_size")
    if (not 128 <= sectors <= 2097152 or sectors % 128
            or type(block_size_bytes) is not int or sectors * 512 != block_size_bytes):
        raise ValueError("invalid or mismatched pool chunk size")
    diff = root[0]
    if diff.attrib != {"left": str(left_id), "right": str(right_id)}:
        raise ValueError("S0/S1 thin ID or direction mismatch")

    # nr_data_blocks is pool capacity, not the logical volume size.
    blocks = (size_bytes + block_size_bytes - 1) // block_size_bytes
    previous_end = 0
    plan = []
    for item in diff:
        if (item.tag not in ("same", "left_only", "right_only", "different")
                or len(item) or item.attrib.keys() != {"begin", "length"}):
            raise ValueError("expected a default thin_delta range")
        begin = _number(item, "begin")
        length = _number(item, "length")
        end = begin + length
        if not length or begin < previous_end or end > blocks:
            raise ValueError(f"empty, unordered, overlapping or out-of-bounds {item.tag} range")
        previous_end = end
        if item.tag == "same":
            continue

        op = "zero" if item.tag == "left_only" else "copy"
        offset = begin * block_size_bytes
        count = min(end * block_size_bytes, size_bytes) - offset
        # Gaps are holes on both sides. Never merge across them or 'same'.
        if (plan and plan[-1]["op"] == op
                and plan[-1]["offset"] + plan[-1]["length"] == offset):
            plan[-1]["length"] += count
        else:
            plan.append({"op": op, "offset": offset, "length": count})
    return plan
