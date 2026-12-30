#!/usr/bin/env python3
"""Check endpoint/key binding in the actual Settings UI through Classic and TSP.

All endpoints and keys are disposable fixtures on localhost. Only booleans and
request paths are recorded; no credentials or request data leave the harness.
Run --expect-red to demonstrate the bug in the prior version (new Settings UI).
Requires pyte==0.8.2, the same test-only dependency as settings_pty.py.
"""
import argparse
import contextlib
import http.server
import json
import os
from pathlib import Path
import select
import tempfile
import threading
import time
import tomllib

from settings_pty import SettingsPane
from tern_pty import Model

# Not credentials: distinct diagnostic strings, accepted by our two loopbacks.
KEY_A = 'fixture-key-a-only-do-not-forward'
KEY_DRAFT = 'fixture-secret-draft-never-saved'


class Gateway(Model):
    def note(self):
        self.server.events.append({
            'route': self.path.split('?', 1)[0],
            'old_bearer': self.headers.get('Authorization') == 'Bearer ' + KEY_A,
        })

    def do_GET(self):
        self.note()
        super().do_GET()

    def do_POST(self):
        self.note()
        super().do_POST()


def gateway(stack):
    server = stack.enter_context(http.server.ThreadingHTTPServer(('127.0.0.1', 0), Gateway))
    server.events = []
    threading.Thread(target=server.serve_forever, daemon=True).start()
    stack.callback(server.shutdown)
    return server


def url(server):
    return f'http://127.0.0.1:{server.server_port}/v1'


def flush(pane, seconds=.20):
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        if select.select([pane.master], [], [], .01)[0]:
            chunk = os.read(pane.master, 65536)
            pane.buf += chunk
            pane.out += chunk
            pane.parse()


def edit(pane, value):
    pane.tx(b'\x15')
    pane.paste(value)
    pane.tx(b'\r')


def popup(pane, key):
    pane.tx(('/settings ' + key + '\r').encode())
    pane.wait(lambda: pane.shown('Settings · ' + key), 'open ' + key)


def back(pane, key):
    pane.tx(b'\x1b')
    pane.wait(lambda: not pane.shown('Settings · ' + key), 'cancel ' + key)


def model_lane(binary, mode, red):
    with contextlib.ExitStack() as stack:
        old, new = gateway(stack), gateway(stack)
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix='tot-key-binding-')))
        (root / 'workspace').mkdir()
        (root / 'config').mkdir()
        cfg = root / 'config/config.toml'
        cfg.write_text('[model]\nendpoint = ' + json.dumps(url(old)) + '\napi_key = '
                       + json.dumps(KEY_A) + '\nmodel = "local-fixture"\n')
        pane = SettingsPane(root, binary, old.server_port, mode, reuse=True)
        stack.callback(pane.cleanup)
        pane.ready()
        pane.wait(lambda: any(e['old_bearer'] for e in old.events), 'fixture key seen at gateway A')
        model = lambda: tomllib.loads(cfg.read_text())['model']
        original = cfg.read_bytes()
        popup(pane, 'model.endpoint')
        edit(pane, url(new))
        pane.wait(lambda: model().get('endpoint') == url(new)
                  or pane.shown('Clear model.api_key') or pane.shown('clear model.api_key'),
                  'saved new endpoint or rejected old key', timeout=12)
        flush(pane)
        saved = model().get('endpoint') == url(new)
        forwarded = any(e['old_bearer'] for e in new.events)
        blocked = not saved and not new.events and cfg.read_bytes() == original
        assert KEY_A.encode() not in pane.out, 'secret echoed by the settings UI'
        if red:
            assert saved and forwarded, 'expected prior-version failure not reproduced'
            print(json.dumps({'frontend': mode, 'expected_red': True, 'new_requests': len(new.events),
                              'old_bearer_forwarded': sum(int(e['old_bearer']) for e in new.events)}), flush=True)
            return
        assert blocked, 'changed destination before old key was explicitly cleared'
        back(pane, 'model.endpoint')
        pane.close_settings()
        # Canonically identical gateway is OK: /v1 and /v1/ map to the same
        # API URL. This is not a blanket restriction on endpoint editing.
        popup(pane, 'model.endpoint')
        edit(pane, url(old) + '/')
        pane.wait(lambda: model().get('endpoint') == url(old) + '/', 'same-gateway spelling saved')
        pane.wait(lambda: not pane.shown('Settings · model.endpoint'), 'editor closed after save')
        assert model().get('api_key') == KEY_A and not new.events
        pane.close_settings()
        # A replacement secret stays in a separate masked editor until Save.
        before_draft = cfg.read_bytes()
        popup(pane, 'model.api_key')
        assert KEY_A.encode() not in pane.out
        pane.paste(KEY_DRAFT)
        pane.wait(lambda: pane.shown('replacement entered'), 'masked replacement draft')
        assert KEY_DRAFT.encode() not in pane.out and cfg.read_bytes() == before_draft
        back(pane, 'model.api_key')
        assert cfg.read_bytes() == before_draft
        pane.close_settings()
        # Explicitly clear the original key, then choose the other endpoint.
        popup(pane, 'model.api_key')
        pane.tx(b'\x12')
        pane.wait(lambda: not model().get('api_key'), 'cleared original key')
        pane.wait(lambda: not pane.shown('Settings · model.api_key'), 'editor closed after reset')
        pane.close_settings()
        popup(pane, 'model.endpoint')
        edit(pane, url(new))
        pane.wait(lambda: model().get('endpoint') == url(new), 'new endpoint saved after clear')
        pane.wait(lambda: bool(new.events), 'new endpoint queried')
        flush(pane)
        assert not model().get('api_key')
        assert all(not e['old_bearer'] for e in new.events)
        assert KEY_A.encode() not in pane.out and KEY_DRAFT.encode() not in pane.out
        print(json.dumps({'frontend': mode, 'blocked_before_rebuild': blocked,
                          'same_gateway_allowed': True, 'secret_draft_masked_and_cancelled': True,
                          'new_gateway_requests_after_clear': len(new.events),
                          'old_bearer_forwarded': 0}), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary')
    parser.add_argument('--expect-red', action='store_true')
    args = parser.parse_args()
    for mode in ('classic', 'tern'):
        model_lane(str(Path(args.binary).resolve()), mode, args.expect_red)


if __name__ == '__main__':
    main()
