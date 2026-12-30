"""Exact tty-restoration oracle shared by the POSIX CLI integration tests."""
import fcntl
import struct
import sys
import termios


def assert_tty_restored(fd, before, label):
    after = termios.tcgetattr(fd)
    if before == after:
        return

    # Darwin may set PENDIN itself when TCSANOW restores ICANON:
    # https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/tty.c
    # (ttioctl's TIOCSETA case, ttnread, ttypend). The first input/readiness
    # query reprocesses that pending input. Do not flush it or change termios
    # from the harness. This is permitted ONLY for an otherwise exact match;
    # e.g. an application that left ICANON/ECHO/ISIG changed must still fail.
    pending = getattr(termios, "PENDIN", 0)
    readiness = getattr(termios, "FIONREAD", None)
    if (sys.platform == "darwin" and pending and readiness is not None
            and after[3] & pending and not before[3] & pending):
        without_pending = list(after)
        without_pending[3] &= ~pending
        if without_pending == before:
            # FIONREAD runs XNU's ttnread/ttypend without consuming the
            # queued input. Re-read all flags, speeds and control characters.
            fcntl.ioctl(fd, readiness, struct.pack("i", 0))
            settled = termios.tcgetattr(fd)
            if settled == before:
                print(f"{label}: Darwin kernel PENDIN settled; all tty attributes restored", flush=True)
                return
            raise AssertionError(
                f"{label}: terminal not restored after readiness query\n"
                f"before={before!r}\nafter={after!r}\nsettled={settled!r}"
            )
    raise AssertionError(f"{label}: terminal not restored\nbefore={before!r}\nafter={after!r}")
