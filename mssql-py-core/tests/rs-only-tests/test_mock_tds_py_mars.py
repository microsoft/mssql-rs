# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Direct wire tests for the MARS, telemetry, and INT-row helpers on mssql-mock-tds-py."""

import socket
import struct
import time

import pytest

mssql_mock_tds = pytest.importorskip("mssql_mock_tds")
PyMockTdsServer = mssql_mock_tds.PyMockTdsServer

_PRELOGIN_PLAIN = bytes([
    0x12, 1, 0, 0x20, 0, 0, 1, 0,
    0, 0, 0x10, 0, 6,
    1, 0, 0x16, 0, 1,
    4, 0, 0x17, 0, 1,
    0xFF,
    16, 0, 0, 0, 0, 0,
    2, 0,
])
_PRELOGIN_MARS = _PRELOGIN_PLAIN[:-1] + b"\x01"
_LOGIN7 = bytes([0x10, 1, 0, 0x66, 0, 0, 1, 0, 94, 0, 0, 0, 4, 0, 0, 0x74, 0, 0x10, 0, 0]) + bytes(82)
_MALFORMED_BATCH = bytes([1, 1, 0, 15, 0, 0, 1, 0, 4, 0, 0, 0, ord("S"), 0, 0xFF])


def _smp_frame(flags: int, sid: int, seq: int, window: int, payload: bytes = b"") -> bytes:
    return struct.pack("<BBHIII", 0x53, flags, sid, 16 + len(payload), seq, window) + payload


def _sql_batch(sql: str) -> bytes:
    text = sql.encode("utf-16-le")
    all_headers = struct.pack("<IIHQ I", 22, 18, 2, 0, 1)
    body = all_headers + text
    header = struct.pack(">BBHHBB", 0x01, 0x01, 8 + len(body), 0, 1, 0)
    return header + body


def _recv_exact(sock: socket.socket, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        assert chunk, "mock server closed the connection unexpectedly"
        buf.extend(chunk)
    return bytes(buf)


def _read_tds_message(sock: socket.socket) -> list[bytes]:
    packets = []
    while True:
        hdr = _recv_exact(sock, 8)
        length = struct.unpack(">H", hdr[2:4])[0]
        packets.append(hdr + _recv_exact(sock, length - 8))
        if hdr[1] & 0x01:
            return packets


def _read_smp_packet(sock: socket.socket, sid: int, wire: bytearray) -> bytes:
    while True:
        if len(wire) >= 8:
            pkt_len = struct.unpack(">H", wire[2:4])[0]
            if len(wire) >= pkt_len:
                pkt = bytes(wire[:pkt_len])
                del wire[:pkt_len]
                return pkt
        hdr = _recv_exact(sock, 16)
        flags, frame_sid, length = struct.unpack_from("<BHI", hdr, 1)
        payload = _recv_exact(sock, length - 16)
        if flags != 0x08 or frame_sid != sid:
            continue
        wire.extend(payload)


def _read_smp_message(sock: socket.socket, sid: int) -> list[bytes]:
    wire = bytearray()
    packets = []
    while True:
        pkt = _read_smp_packet(sock, sid, wire)
        packets.append(pkt)
        if pkt[1] & 0x01:
            return packets


def _connect_and_login(port: int, *, mars: bool) -> socket.socket:
    sock = socket.create_connection(("127.0.0.1", port), timeout=5)
    sock.sendall(_PRELOGIN_MARS if mars else _PRELOGIN_PLAIN)
    _read_tds_message(sock)
    sock.sendall(_LOGIN7)
    _read_tds_message(sock)
    return sock


def _wait_for_connection(server, pred, timeout: float = 5.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        conns = server.get_connections()
        if conns and pred(conns[0]):
            return conns[0]
        time.sleep(0.02)
    raise AssertionError(
        f"connection did not satisfy predicate: {[(c.mars_negotiated, c.opened_sids, c.protocol_violations) for c in server.get_connections()]}"
    )


def _parse_int_rows(payload: bytes) -> tuple[list[str], list[list[int]]]:
    assert payload[0] == 0x81, f"expected COLMETADATA (0x81), got 0x{payload[0]:02x}"
    col_count = struct.unpack_from("<H", payload, 1)[0]
    pos = 3
    columns = []
    for _ in range(col_count):
        # UserType(4) + Flags(2) + INTN(0x26) + MaxLen(4) + B_VARCHAR name
        assert payload[pos + 6 : pos + 8] == b"\x26\x04"
        name_chars = payload[pos + 8]
        name_end = pos + 9 + name_chars * 2
        columns.append(payload[pos + 9 : name_end].decode("utf-16-le"))
        pos = name_end
    rows = []
    while payload[pos] == 0xD1:
        pos += 1
        row = []
        for _ in range(col_count):
            assert payload[pos] == 4
            row.append(struct.unpack_from("<i", payload, pos + 1)[0])
            pos += 5
        rows.append(row)
    assert payload[pos] == 0xFD, f"expected DONE (0xFD), got 0x{payload[pos]:02x}"
    return columns, rows


def test_register_int_rows_returns_registered_rows_and_validates_shape():
    with PyMockTdsServer(port=0) as server:
        with pytest.raises(ValueError, match="column list"):
            server.register_int_rows("SELECT BAD", [], [])
        with pytest.raises(ValueError, match="column list"):
            server.register_int_rows("SELECT BAD", ["a", "b"], [[1]])

        server.register_int_rows("SELECT CUSTOM", ["a", "b"], [[11, 12], [21, 22]])

        # Wire metadata bounds: COLMETADATA column count < 65,535 (0xFFFF is NoMetaData)
        # and B_VARCHAR column name <= 255 UTF-16 code units (BMP and surrogate pairs).
        # Rejected calls must leave an existing registration untouched.
        for bad_columns in (
            ["a" * 256],
            ["\U0001f600" * 128],  # 128 scalars, 256 UTF-16 code units
            ["c"] * 65535,
        ):
            with pytest.raises(ValueError):
                server.register_int_rows("SELECT CUSTOM", bad_columns, [])

        # Boundary names at exactly 255 UTF-16 code units (BMP and surrogate pair) succeed on wire.
        bmp_max = "a" * 255
        surrogate_max = "\U0001f600" * 127 + "z"  # 254 + 1 = 255 UTF-16 code units
        server.register_int_rows("SELECT MAXNAME", [bmp_max, surrogate_max], [[7, 8]])

        with _connect_and_login(server.port, mars=False) as sock:
            sock.sendall(_sql_batch("SELECT CUSTOM"))
            packets = _read_tds_message(sock)
            assert _parse_int_rows(b"".join(pkt[8:] for pkt in packets)) == (
                ["a", "b"],
                [[11, 12], [21, 22]],
            )
            sock.sendall(_sql_batch("SELECT MAXNAME"))
            packets = _read_tds_message(sock)
            assert _parse_int_rows(b"".join(pkt[8:] for pkt in packets)) == (
                [bmp_max, surrogate_max],
                [[7, 8]],
            )


def test_mars_telemetry_reports_negotiation_sids_and_violations():
    with PyMockTdsServer(port=0) as server:
        with _connect_and_login(server.port, mars=False) as sock:
            sock.sendall(_sql_batch("SELECT 1"))
            _read_tds_message(sock)
        plain = _wait_for_connection(server, lambda c: c.transport_closed)
        assert plain.mars_negotiated is False
        assert plain.opened_sids == []
        assert plain.protocol_violations == []

    with PyMockTdsServer(port=0) as server:
        with _connect_and_login(server.port, mars=True) as sock:
            sock.sendall(_smp_frame(0x01, 0, 0, 4) + _smp_frame(0x08, 0, 1, 4, _sql_batch("SELECT 1")))
            _read_smp_message(sock, sid=0)
            clean = _wait_for_connection(server, lambda c: c.opened_sids == [0])
            assert clean.mars_negotiated is True
            assert clean.protocol_violations == []

            sock.sendall(_smp_frame(0x08, 0, 2, 4, _MALFORMED_BATCH))
            _read_smp_message(sock, sid=0)
            broken = _wait_for_connection(server, lambda c: len(c.protocol_violations) >= 2)
        closed = _wait_for_connection(server, lambda c: c.transport_closed)
        expected_prefixes = [
            "SqlBatch message on SID 0 has no Transaction Descriptor header",
            "SqlBatch message on SID 0 has a SQLText of 3 bytes",
        ]
        assert len(broken.protocol_violations) == 2
        assert closed.protocol_violations == broken.protocol_violations
        for violation, prefix in zip(closed.protocol_violations, expected_prefixes):
            assert violation.startswith(prefix), violation


def test_clear_connections_reseeds_live_mars_connection_before_disconnect():
    with PyMockTdsServer(port=0) as server:
        with _connect_and_login(server.port, mars=True) as sock:
            sock.sendall(
                _smp_frame(0x01, 0, 0, 4) + _smp_frame(0x08, 0, 1, 4, _sql_batch("SELECT 1"))
            )
            _read_smp_message(sock, sid=0)
            before_clear = _wait_for_connection(server, lambda c: c.request_count == 1)
            assert before_clear.mars_negotiated is True
            assert before_clear.opened_sids == [0]
            assert before_clear.transport_closed is False

            server.clear_connections()
            assert server.connection_count() == 0
            assert server.get_connections() == []

            # A subsequent request on the still-live MARS connection must re-seed a
            # coherent snapshot before disconnect.
            sock.sendall(_smp_frame(0x08, 0, 2, 4, _sql_batch("SELECT 1")))
            _read_smp_message(sock, sid=0)
            after_clear = _wait_for_connection(server, lambda c: c.request_count == 2)
            assert server.connection_count() == 1
            assert after_clear.authenticated is True
            assert after_clear.mars_negotiated is True
            assert after_clear.opened_sids == [0]
            assert after_clear.protocol_violations == []
            assert after_clear.transport_closed is False

            # A third request returns to incremental delta appends without duplicating history.
            sock.sendall(_smp_frame(0x08, 0, 3, 4, _sql_batch("SELECT 1")))
            _read_smp_message(sock, sid=0)
            third = _wait_for_connection(server, lambda c: c.request_count == 3)
            assert third.opened_sids == [0]
            assert third.transport_closed is False

        closed = _wait_for_connection(server, lambda c: c.transport_closed)
        assert closed.request_count == 3
        assert closed.opened_sids == [0]
        assert closed.protocol_violations == []


def test_empty_eom_delay_ms_holds_back_the_payload_free_eom_packet():
    delay_ms = 300
    hold_probe_s = 0.08
    with PyMockTdsServer(port=0, empty_eom_delay_ms=delay_ms) as server:
        with _connect_and_login(server.port, mars=True) as sock:
            sock.sendall(_smp_frame(0x01, 0, 0, 4))
            batch = _sql_batch("SELECT 1")
            sock.sendall(_smp_frame(0x08, 0, 1, 4, batch))
            wire = bytearray()

            # Read and assert the non-EOM DONE packet separately from the withheld empty EOM.
            done_pkt = _read_smp_packet(sock, sid=0, wire=wire)
            done_arrived = time.monotonic()
            assert (done_pkt[1] & 0x01) == 0x00, "DONE packet must clear EOM while empty EOM is held"
            assert _parse_int_rows(done_pkt[8:]) == ([""], [[1]])
            assert not wire, "empty EOM must not be coalesced with the DONE packet"

            sock.settimeout(hold_probe_s)
            with pytest.raises(TimeoutError):
                _read_smp_packet(sock, sid=0, wire=wire)

            sock.settimeout(5.0)
            eom_pkt = _read_smp_packet(sock, sid=0, wire=wire)
            eom_gap = time.monotonic() - done_arrived
        closed = _wait_for_connection(server, lambda c: c.transport_closed)
        assert closed.protocol_violations == []
        assert len(eom_pkt) == 8 and (eom_pkt[1] & 0x01) == 0x01
        assert eom_pkt[6] == ((done_pkt[6] + 1) & 0xFF)
        assert eom_gap >= (delay_ms / 1000.0) * 0.5, f"empty EOM arrived only {eom_gap:.3f}s after DONE"
