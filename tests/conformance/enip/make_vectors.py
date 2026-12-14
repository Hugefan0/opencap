#!/usr/bin/env python3
"""Writes the EtherNet/IP vectors (addresses, values, frames) next to this file.

Everything here is derived by hand or with a second, independent encoder written in Python from ODVA's public description of
the encapsulation protocol and the CIP common services (struct.pack, not the driver's code). Nothing is captured from a real
device and no independent open-source EtherNet/IP stack was available to this project offline: the frames say what the
encoding should be, the way the fields are laid out in the specification, and the driver is held to them. Run:
    python3 tests/conformance/enip/make_vectors.py
"""
import json
import os
import struct

HERE = os.path.dirname(os.path.abspath(__file__))
GEN = ("written by hand from ODVA's public description of EtherNet/IP encapsulation and the CIP common services; frames built "
       "by make_vectors.py with struct.pack, independent of the driver. Not captured from a device.")


def write(area, name, description, vectors):
    os.makedirs(os.path.join(HERE, area), exist_ok=True)
    doc = {"format": 1, "area": "enip/" + area, "description": description, "generated_by": GEN, "vectors": vectors}
    lines = [json.dumps(v, separators=(",", ":")) for v in vectors]
    head = json.dumps({k: v for k, v in doc.items() if k != "vectors"}, indent=1)[:-2]
    with open(os.path.join(HERE, area, name), "w") as f:
        f.write(head + ',\n "vectors": [\n ' + ",\n ".join(lines) + "\n ]\n}\n")


def v(id, description, inp, expected):
    return {"id": id, "description": description, "input": inp, "expected": expected}


# ------------------------------------------------------------------------------------------------------------ addresses
def ok(text, kind, canonical, **kw):
    e = {"kind": kind, "text": canonical, "offset": kw.get("offset", 0), "bit": kw.get("bit"), "text_kind": kw.get("text_kind")}
    e.update({k: val for k, val in kw.items() if k in ("class", "instance", "attribute")})
    return e


valid = [
    v("asm", "an assembly instance", {"address": "asm:100"}, ok("", "assembly", "asm:100", instance=100)),
    v("asm-hex", "an instance in hexadecimal", {"address": "asm:0x64"}, ok("", "assembly", "asm:100", instance=100)),
    v("asm-case", "prefixes are not case sensitive", {"address": "ASM:100"}, ok("", "assembly", "asm:100", instance=100)),
    v("asm-long", "the long prefix", {"address": "assembly:100"}, ok("", "assembly", "asm:100", instance=100)),
    v("asm-offset", "a byte offset", {"address": "asm:100+4"}, ok("", "assembly", "asm:100+4", instance=100, offset=4)),
    v("asm-offset-hex", "an offset in hexadecimal", {"address": "asm:100+0x10"}, ok("", "assembly", "asm:100+16", instance=100, offset=16)),
    v("asm-bit", "bit 3 of byte 2", {"address": "asm:101+2.3"}, ok("", "assembly", "asm:101+2.3", instance=101, offset=2, bit=3)),
    v("asm-bit-only", "a bit counted from byte 0", {"address": "asm:101.12"}, ok("", "assembly", "asm:101.12", instance=101, bit=12)),
    v("asm-spaces", "spaces are ignored", {"address": "  asm:100 + 4 "}, ok("", "assembly", "asm:100+4", instance=100, offset=4)),
    v("asm-ascii", "text up to a NUL", {"address": "asm:100+8:ascii"}, ok("", "assembly", "asm:100+8:ascii", instance=100, offset=8, text_kind="ascii")),
    v("attr", "an attribute", {"address": "attr:0x01/1/7"}, ok("", "attribute", "attr:0x01/1/7", **{"class": 1, "instance": 1, "attribute": 7})),
    v("attr-bare", "the bare form is an attribute", {"address": "0x01/1/7"}, ok("", "attribute", "attr:0x01/1/7", **{"class": 1, "instance": 1, "attribute": 7})),
    v("attr-decimal", "decimal numbers", {"address": "attr:15/7/2"}, ok("", "attribute", "attr:0x0f/7/2", **{"class": 15, "instance": 7, "attribute": 2})),
    v("attr-spaces", "spaces in the path", {"address": " attr: 1 / 1 / 7 "}, ok("", "attribute", "attr:0x01/1/7", **{"class": 1, "instance": 1, "attribute": 7})),
    v("attr-class-instance-0", "instance 0 is the class itself", {"address": "attr:0x04/0/1"}, ok("", "attribute", "attr:0x04/0/1", **{"class": 4, "instance": 0, "attribute": 1})),
    v("attr-wide", "a class above 255", {"address": "attr:0x300/1/2"}, ok("", "attribute", "attr:0x300/1/2", **{"class": 0x300, "instance": 1, "attribute": 2})),
    v("attr-short-string", "a SHORT_STRING attribute", {"address": "attr:1/1/7:short"}, ok("", "attribute", "attr:0x01/1/7:short", **{"class": 1, "instance": 1, "attribute": 7}, text_kind="short")),
    v("attr-string", "a STRING attribute", {"address": "attr:0x64/3/5:string"}, ok("", "attribute", "attr:0x64/3/5:string", **{"class": 0x64, "instance": 3, "attribute": 5}, text_kind="string")),
    v("all", "every attribute of an instance", {"address": "all:0x01/1"}, ok("", "all", "all:0x01/1", **{"class": 1, "instance": 1})),
    v("all-offset", "a field of the Get_Attributes_All reply", {"address": "all:1/1+14:short"}, ok("", "all", "all:0x01/1+14:short", **{"class": 1, "instance": 1}, offset=14, text_kind="short")),
]
write("addresses", "valid.json", "EtherNet/IP tag addresses that parse, with the canonical text opencap writes back.", valid)

invalid = [
    v("empty", "nothing", {"address": ""}, {"error": "empty"}),
    v("blank", "only spaces", {"address": "   "}, {"error": "empty"}),
    v("write", "a write prefix", {"address": "write:asm:100"}, {"error": "read_only"}),
    v("write-upper", "a write prefix in capitals", {"address": "WRITE:attr:1/1/7"}, {"error": "read_only"}),
    v("set", "set", {"address": "set:1/1/7"}, {"error": "read_only"}),
    v("service", "a service number", {"address": "svc:0x10/1/1/1"}, {"error": "read_only"}),
    v("reset", "the Reset service", {"address": "reset:0x01/1"}, {"error": "read_only"}),
    v("symbol", "a Logix tag name", {"address": "MAIN.nCounter"}, {"error": "form"}),
    v("asm-empty", "no instance", {"address": "asm:"}, {"error": "number"}),
    v("asm-text", "a word as instance", {"address": "asm:abc"}, {"error": "number"}),
    v("asm-negative", "a negative instance", {"address": "asm:-1"}, {"error": "number"}),
    v("asm-zero", "assembly instance 0 is the class", {"address": "asm:0"}, {"error": "range"}),
    v("asm-huge", "an instance above 32 bits", {"address": "asm:4294967296"}, {"error": "range"}),
    v("offset-empty", "a plus and nothing", {"address": "asm:100+"}, {"error": "number"}),
    v("offset-huge", "an offset above 65535", {"address": "asm:100+70000"}, {"error": "range"}),
    v("offset-twice", "two offsets", {"address": "asm:100+4+4"}, {"error": "form"}),
    v("bit-text", "a bit that is not a number", {"address": "asm:100.x"}, {"error": "number"}),
    v("bit-64", "a bit is 0 to 63", {"address": "asm:100.64"}, {"error": "range"}),
    v("bit-before-offset", "the offset comes before the bit", {"address": "asm:100.3+4"}, {"error": "form"}),
    v("attr-two", "an attribute needs three numbers", {"address": "attr:1/1"}, {"error": "form"}),
    v("attr-four", "four numbers", {"address": "attr:1/1/7/2"}, {"error": "form"}),
    v("attr-class-0", "class 0 does not exist", {"address": "attr:0/1/1"}, {"error": "range"}),
    v("attr-class-wide", "a class is 16 bits", {"address": "attr:0x10000/1/1"}, {"error": "range"}),
    v("attr-attribute-0", "attribute 0 is reserved", {"address": "attr:1/1/0"}, {"error": "range"}),
    v("all-attribute", "Get_Attributes_All has no attribute", {"address": "all:1/1/7"}, {"error": "form"}),
    v("text-form", "an unknown text form", {"address": "asm:100:float"}, {"error": "form"}),
]
write("addresses", "invalid.json", "Strings that are not EtherNet/IP tag addresses, with the reason.", invalid)

# ------------------------------------------------------------------------------------------------------------ values
def val(id, description, hexdata, dtype, expected, at=0, bit=None, text=None):
    i = {"hex": hexdata, "dtype": dtype, "at": at}
    if bit is not None:
        i["bit"] = bit
    if text is not None:
        i["text"] = text
    return v(id, description, i, expected)


vals = [
    val("uint8", "a USINT", "ff", "uint8", {"value": 255}),
    val("int8", "a SINT", "80", "int8", {"value": -128}),
    val("uint16", "a UINT, little-endian", "3412", "uint16", {"value": 0x1234}),
    val("int16", "an INT", "ffff", "int16", {"value": -1}),
    val("uint32", "a UDINT", "78563412", "uint32", {"value": 0x12345678}),
    val("uint32-max", "a UDINT of 2^32-1", "ffffffff", "uint32", {"value": 4294967295}),
    val("int32", "a DINT", "c01dfeff", "int32", {"value": -123456}),
    val("uint64", "a ULINT above int64", "ffffffffffffffff", "uint64", {"value": 18446744073709551615}),
    val("int64", "an LINT", "ffffffffffffdfff", "int64", {"value": -9007199254740993}),
    val("float32", "a REAL", "0000c03f", "float32", {"value": 1.5}),
    val("float32-neg", "a negative REAL", "000080be", "float32", {"value": -0.25}),
    val("float64", "an LREAL", "182d4454fb210940", "float64", {"value": 3.141592653589793}),
    val("float32-nan", "a REAL that is not a number", "0000c07f", "float32", {"quality": "bad_decode"}),
    val("float32-inf", "an infinite REAL", "0000807f", "float32", {"quality": "bad_decode"}),
    val("offset", "a UINT at byte 2", "0000cdab", "uint16", {"value": 0xABCD}, at=2),
    val("bool-byte", "a byte is true when not zero", "02", "bool", {"value": True}),
    val("bool-zero", "and false when zero", "00", "bool", {"value": False}),
    val("bool-bit-set", "bit 3", "08", "bool", {"value": True}, bit=3),
    val("bool-bit-clear", "bit 2 of the same byte", "08", "bool", {"value": False}, bit=2),
    val("short-string", "a SHORT_STRING", "0548454c4c4f", "string", {"value": "HELLO"}),
    val("short-string-offset", "a SHORT_STRING after a UINT", "ffff0348454c", "string", {"value": "HEL"}, at=2),
    val("string", "a STRING with a 16-bit length", "02004f4b", "string", {"value": "OK"}, text="string"),
    val("ascii", "text up to a NUL", "6162630000646566", "string", {"value": "abc"}, text="ascii"),
    val("ascii-padded", "trailing spaces are dropped", "61622020", "string", {"value": "ab"}, text="ascii"),
    val("ascii-no-nul", "text to the end of the data", "616263", "string", {"value": "abc"}, text="ascii"),
    val("short-string-too-long", "a length past the data", "09616263", "string", {"quality": "bad_decode"}),
    val("empty-string", "a SHORT_STRING of length 0", "00", "string", {"value": ""}),
    val("short-data", "four bytes where six are needed", "01020304", "uint32", {"quality": "bad_decode"}, at=2),
    val("no-data", "no bytes", "", "uint8", {"quality": "bad_decode"}),
]
write("values", "decode.json", "Bytes of a CIP reply to opencap values and quality.", vals)

# ------------------------------------------------------------------------------------------------------------ frames
def header(command, payload, session=0, context=b"\x00" * 8):
    return struct.pack("<HHII8sI", command, len(payload), session, 0, context, 0) + payload


def path(cls, inst, attr=None):
    p = b""
    p += bytes([0x20, cls]) if cls <= 0xFF else struct.pack("<BBH", 0x21, 0, cls)
    if inst <= 0xFF:
        p += bytes([0x24, inst])
    elif inst <= 0xFFFF:
        p += struct.pack("<BBH", 0x25, 0, inst)
    else:
        p += struct.pack("<BBI", 0x26, 0, inst)
    if attr is not None:
        p += bytes([0x30, attr]) if attr <= 0xFF else struct.pack("<BBH", 0x31, 0, attr)
    return p


def rr(service, p):
    msg = bytes([service, len(p) // 2]) + p
    return struct.pack("<IHH", 0, 10, 2) + struct.pack("<HH", 0, 0) + struct.pack("<HH", 0xB2, len(msg)) + msg


ctx = bytes([1, 2, 3, 4, 5, 6, 7, 8])
frames = []
for id, description, req, data in [
    ("register", "RegisterSession", {"kind": "register"}, header(0x65, struct.pack("<HH", 1, 0), 0, ctx)),
    ("unregister", "UnregisterSession", {"kind": "unregister", "session": 0x11223344}, header(0x66, b"", 0x11223344, ctx)),
    ("identity-vendor", "Get_Attribute_Single of the Identity vendor id",
     {"kind": "single", "session": 0x11223344, "class": 1, "instance": 1, "attribute": 1},
     header(0x6F, rr(0x0E, path(1, 1, 1)), 0x11223344, ctx)),
    ("assembly-data", "Get_Attribute_Single of assembly 100 data",
     {"kind": "single", "session": 7, "class": 4, "instance": 100, "attribute": 3},
     header(0x6F, rr(0x0E, path(4, 100, 3)), 7, ctx)),
    ("wide-instance", "an instance above 255 uses a 16-bit segment",
     {"kind": "single", "session": 7, "class": 4, "instance": 300, "attribute": 3},
     header(0x6F, rr(0x0E, path(4, 300, 3)), 7, ctx)),
    ("wide-class", "a class above 255 uses a 16-bit segment",
     {"kind": "single", "session": 7, "class": 0x300, "instance": 1, "attribute": 2},
     header(0x6F, rr(0x0E, path(0x300, 1, 2)), 7, ctx)),
    ("huge-instance", "an instance above 65535 uses a 32-bit segment",
     {"kind": "single", "session": 7, "class": 0x64, "instance": 70000, "attribute": 1},
     header(0x6F, rr(0x0E, path(0x64, 70000, 1)), 7, ctx)),
    ("all-identity", "Get_Attributes_All of the Identity object",
     {"kind": "all", "session": 0x11223344, "class": 1, "instance": 1},
     header(0x6F, rr(0x01, path(1, 1)), 0x11223344, ctx)),
]:
    frames.append(v(id, description, {"context": ctx.hex(), "request": req}, {"hex": data.hex()}))
write("frames", "requests.json", "Request frames: the bytes the codec must produce.", frames)


def reply_rr(cip, session=7):
    p = struct.pack("<IHH", 0, 0, 2) + struct.pack("<HH", 0, 0) + struct.pack("<HH", 0xB2, len(cip)) + cip
    return header(0x6F, p, session, ctx)


identity = struct.pack("<HHHBBHI", 1, 12, 43, 3, 11, 0x30, 0xC0FFEE) + bytes([13]) + b"PowerFlex 525"
replies = [
    v("register-ok", "the RegisterSession reply", {"frame": header(0x65, struct.pack("<HH", 1, 0), 0x01000001, ctx).hex()},
      {"kind": "register", "session": 0x01000001}),
    v("register-refused", "RegisterSession refused: unsupported protocol revision",
      {"frame": header(0x65, struct.pack("<HH", 1, 0), 0, ctx)[:8].hex() + struct.pack("<I", 0x69).hex() + header(0x65, struct.pack("<HH", 1, 0), 0, ctx)[12:].hex()},
      {"kind": "register-error"}),
    v("single-data", "Get_Attribute_Single answered with a UINT", {"frame": reply_rr(bytes([0x8E, 0, 0, 0, 0x34, 0x12])).hex()},
      {"kind": "cip", "service": 0x8E, "status": 0, "extended": [], "data": "3412"}),
    v("single-not-supported", "attribute not supported", {"frame": reply_rr(bytes([0x8E, 0, 0x14, 0])).hex()},
      {"kind": "cip", "service": 0x8E, "status": 0x14, "extended": [], "data": ""}),
    v("single-extended", "path destination unknown with an additional status word", {"frame": reply_rr(bytes([0x8E, 0, 0x05, 1, 0x00, 0x00])).hex()},
      {"kind": "cip", "service": 0x8E, "status": 0x05, "extended": [0], "data": ""}),
    v("all-identity", "Get_Attributes_All of the Identity object", {"frame": reply_rr(bytes([0x81, 0, 0, 0]) + identity).hex()},
      {"kind": "cip", "service": 0x81, "status": 0, "extended": [], "data": identity.hex(),
       "identity": {"vendor_id": 1, "device_type": 12, "product_code": 43, "revision": "3.011", "serial": 0xC0FFEE, "product_name": "PowerFlex 525"}}),
    v("bad-session", "SendRRData refused with invalid session handle", {"frame": header(0x6F, b"", 7, ctx)[:8].hex() + struct.pack("<I", 0x64).hex() + header(0x6F, b"", 7, ctx)[12:].hex()},
      {"kind": "encap-error", "status": 0x64}),
]
write("frames", "replies.json", "Reply frames and what they decode to.", replies)
print("written")
