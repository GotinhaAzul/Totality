"""Prove the tty oracle checks actual restoration and never repairs a leak."""
import os
import pty
import subprocess
import sys
import termios
import tty
import unittest
from unittest.mock import patch

import terminal_restore
from tern_pty import CLASSIC_SCREEN, SYNC_BEGIN, SYNC_END, Pane, classic_frame_ready


class TerminalRestoreTest(unittest.TestCase):
    def setUp(self):
        self.master, self.slave = pty.openpty()
        self.addCleanup(os.close, self.master)
        self.addCleanup(os.close, self.slave)
        self.before = termios.tcgetattr(self.slave)

    def test_real_raw_canonical_roundtrip(self):
        # The app's terminal library restores ICANON with tcsetattr. Check
        # this kernel's raw->canonical roundtrip independently of the app.
        tty.setraw(self.slave, termios.TCSANOW)
        termios.tcsetattr(self.slave, termios.TCSANOW, self.before)
        terminal_restore.assert_tty_restored(self.slave, self.before, "PTY calibration")
        self.assertEqual(termios.tcgetattr(self.slave), self.before)

    def test_real_raw_leak_is_not_repaired(self):
        tty.setraw(self.slave, termios.TCSANOW)
        leaked = termios.tcgetattr(self.slave)
        self.assertNotEqual(leaked, self.before)
        with self.assertRaisesRegex(AssertionError, "terminal not restored"):
            terminal_restore.assert_tty_restored(self.slave, self.before, "raw leak")
        self.assertEqual(termios.tcgetattr(self.slave), leaked)

    def test_pending_only_must_actually_settle(self):
        # Fault-model the Darwin transition on every POSIX runner; the actual
        # Darwin kernel behavior is covered separately by the real PTY above.
        pending = termios.PENDIN
        transient = list(self.before)
        self.assertFalse(transient[3] & pending)
        transient[3] |= pending
        for settled in (self.before, transient):
            with (self.subTest(settled=settled),
                  patch.object(terminal_restore.sys, "platform", "darwin"),
                  patch.object(termios, "tcgetattr", side_effect=[transient, settled]),
                  patch.object(terminal_restore.fcntl, "ioctl") as ioctl):
                if settled == self.before:
                    terminal_restore.assert_tty_restored(self.slave, self.before, "pending transition")
                else:
                    with self.assertRaisesRegex(AssertionError, "not restored after readiness query"):
                        terminal_restore.assert_tty_restored(self.slave, self.before, "still pending")
                ioctl.assert_called_once()

    def test_pending_cannot_hide_changed_flags(self):
        leaked = list(self.before)
        leaked[3] = (leaked[3] | termios.PENDIN) ^ termios.ECHO
        with (patch.object(terminal_restore.sys, "platform", "darwin"),
              patch.object(termios, "tcgetattr", return_value=leaked),
              patch.object(terminal_restore.fcntl, "ioctl") as ioctl):
            with self.assertRaisesRegex(AssertionError, "terminal not restored"):
                terminal_restore.assert_tty_restored(self.slave, self.before, "echo leak")
            ioctl.assert_not_called()

    def test_missing_readiness_api_does_not_skip_comparison(self):
        pending = list(self.before)
        pending[3] |= termios.PENDIN
        with (patch.object(terminal_restore.sys, "platform", "darwin"),
              patch.object(termios, "FIONREAD", None, create=True),
              patch.object(termios, "tcgetattr", return_value=pending),
              patch.object(terminal_restore.fcntl, "ioctl") as ioctl):
            with self.assertRaisesRegex(AssertionError, "terminal not restored"):
                terminal_restore.assert_tty_restored(self.slave, self.before, "missing read API")
            ioctl.assert_not_called()

    def test_classic_entry_is_not_a_rendered_frame(self):
        self.assertFalse(classic_frame_ready(CLASSIC_SCREEN))
        self.assertFalse(classic_frame_ready(CLASSIC_SCREEN + SYNC_BEGIN + b"partial"))
        self.assertFalse(classic_frame_ready(SYNC_BEGIN + SYNC_END + CLASSIC_SCREEN))
        self.assertTrue(classic_frame_ready(CLASSIC_SCREEN + SYNC_BEGIN + b"complete" + SYNC_END))

    def test_exit_drains_real_pty_output_queue(self):
        # A deterministic control using a real PTY: after reading the ONE
        # quit key, the child writes far more than a PTY can buffer and only
        # then restores its terminal. The former child.wait() without reads
        # cannot complete. This is not a speed assertion; the parent has
        # deliberately withheld all output consumption.
        script = """
import os, termios, tty
before = termios.tcgetattr(0)
try:
    tty.setraw(0, termios.TCSANOW)
    os.write(1, b"ready")
    assert os.read(0, 1) == b"\\x04"
    data = b"x" * 262144 + b"done"
    while data:
        data = data[os.write(1, data):]
finally:
    termios.tcsetattr(0, termios.TCSANOW, before)
"""
        pane = Pane.__new__(Pane)
        pane.master, pane.slave = self.master, self.slave
        pane.buf = pane.out = b""
        pane.child = subprocess.Popen(
            [sys.executable, "-c", script], stdin=self.slave, stdout=self.slave,
            stderr=self.slave, start_new_session=True,
        )

        def reap():
            if pane.child.poll() is None:
                pane.child.kill()
            pane.child.wait(timeout=8)

        self.addCleanup(reap)
        pane.wait(lambda: b"ready" in pane.out, "raw child ready")
        pane.tx(b"\x04")
        with self.assertRaises(subprocess.TimeoutExpired):
            pane.child.wait(timeout=0.2)
        pane.wait_for_exit("drained child")
        self.assertEqual(pane.child.returncode, 0)
        self.assertEqual(pane.out, b"ready" + b"x" * 262144 + b"done")
        terminal_restore.assert_tty_restored(self.slave, self.before, "drain calibration")
