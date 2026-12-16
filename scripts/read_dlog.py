#!/usr/bin/env python3
"""
read_dlog.py — read the Cryo-con Model 22C's own data log (DLOG) into a CSV.

The 22C can log both of its inputs by itself — System -> DataLogging on its
web page, or `DLOG:STATE ON` on the command port — at its own pace and with
no computer attached. `DLOG?` then returns the whole buffer (a circular
1365 records), one record per line,

    <#>, MM/DD/YYYY, HR:MN,SC, ChA, ChB

ended by a line holding only a semicolon. This script sends that query and
writes `timestamp,input_A_K,input_B_K,record` rows.

Why it exists: a record made by the instrument itself is the reference when
the question is whether cryocon-gui's polling influences the controller
(the heater-power oscillation at the start of heating ramps). Enable the
log, start the ramp, DISCONNECT the app for a while, then read the log and
compare against a run with the app connected.

NB 1: the 22C accepts one TCP client at a time — disconnect cryocon-gui
     before reading, or the query will go unanswered.
NB 2: timestamps come from the controller's own clock (System -> Date/Time
     on its web page). If that was never set, only the intervals between
     the records are meaningful (they are DLOG:INTERVAL apart).

Usage:  python3 read_dlog.py [host[:port]] [-o out.csv] [--timeout 420]
        (default 192.168.1.5:5000; the mock simulator: 127.0.0.1:15000)
"""

import argparse
import datetime
import socket
import sys

DEFAULT_ADDR = "192.168.1.5:5000"
# "Reading a full log buffer takes about six minutes" — Model 22C User's Guide
DEFAULT_TIMEOUT_S = 420.0


def fetch(host, port, timeout_s):
    """Send `DLOG?` and return the reply's lines (without the final ';')."""
    with socket.create_connection((host, port), timeout=10.0) as sock:
        sock.settimeout(timeout_s)
        sock.sendall(b"DLOG?\r\n")
        buf = b""
        while True:
            # the end of transmission is a line that holds only ';'
            lines = buf.decode("iso-8859-1", "replace").split("\n")
            if len(lines) > 1 and lines[-2].strip() == ";":
                return [ln.strip() for ln in lines[:-2] if ln.strip()]
            data = sock.recv(4096)
            if not data:
                # the controller closed the connection: take what there is
                return [ln.strip() for ln in lines if ln.strip() and ln.strip() != ";"]
            buf += data


def parse_temp(text):
    """A channel value, or '' when the controller reported no reading."""
    try:
        return "%.6f" % float(text)
    except ValueError:
        return ""


def parse_record(line):
    """'<#>, MM/DD/YYYY, HR:MN,SC, ChA, ChB' -> (timestamp, a, b, n) or None."""
    fields = [f.strip() for f in line.split(",")]
    if len(fields) < 5:
        return None
    number, date, clock, a, b = fields[0], fields[1], fields[2], fields[3], fields[4]
    try:
        stamp = datetime.datetime.strptime(
            "%s %s" % (date, clock), "%m/%d/%Y %H:%M:%S"
        ).strftime("%Y-%m-%d %H:%M:%S")
    except ValueError:
        stamp = "%s %s" % (date, clock)  # not the documented format: keep it as is
    return stamp, parse_temp(a), parse_temp(b), number


def main():
    parser = argparse.ArgumentParser(
        description="read the 22C's internal data log (DLOG) as CSV")
    parser.add_argument("address", nargs="?", default=DEFAULT_ADDR,
                        help="host[:port] of the controller (default %(default)s)")
    parser.add_argument("-o", "--output",
                        help="write the CSV here instead of to stdout")
    parser.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT_S,
                        help="seconds to wait for the whole buffer "
                             "(default %(default)s; a full one takes minutes)")
    args = parser.parse_args()

    host, _, port = args.address.rpartition(":")
    host, port = host or args.address, int(port or 5000)
    try:
        lines = fetch(host, port, args.timeout)
    except OSError as exc:
        raise SystemExit("cannot read the data log from %s:%d: %s" % (host, port, exc))

    records = []
    for line in lines:
        record = parse_record(line)
        if record is None:
            print("skipping an unrecognized record: %r" % line, file=sys.stderr)
        else:
            records.append(record)

    out = open(args.output, "w", encoding="utf-8") if args.output else sys.stdout
    try:
        out.write("timestamp,input_A_K,input_B_K,record\n")
        for stamp, a, b, number in records:
            out.write("%s,%s,%s,%s\n" % (stamp, a, b, number))
    finally:
        if args.output:
            out.close()

    print("%d record(s)%s" % (
        len(records), " -> %s" % args.output if args.output else ""), file=sys.stderr)
    if records:
        print("from %s to %s; channel A %s..%s K" % (
            records[0][0], records[-1][0],
            records[0][1] or "?", records[-1][1] or "?"), file=sys.stderr)
    if not records:
        print("the buffer is empty — is DataLogging switched on (System page), "
              "and has one interval passed?", file=sys.stderr)


if __name__ == "__main__":
    main()
