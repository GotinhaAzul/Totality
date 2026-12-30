#!/usr/bin/env python3
"""Real concurrent Classic and Tern sessions: a credential stays with its destination.

Uses isolated homes, two loopback HTTP fixtures, no model weights, no physical
media, and only a throwaway bearer string. --expect-red exercises the actual
v0.8.1 leak (not a fabricated failed assertion). Default is the CI green gate.
"""
import argparse
import contextlib
import http.server
import json
import os
from pathlib import Path
import tempfile
import threading
import time
import tomllib

from settings_pty import SettingsPane
from settings_endpoint_keys import Gateway, url, popup, edit, flush, KEY_A


class HeldGateway(Gateway):
    def pause(self):
        if self.server.hold is not None:
            self.server.entered.set()
            self.server.hold.wait(8)

    def do_GET(self):
        self.pause()
        with contextlib.suppress(BrokenPipeError, ConnectionResetError):
            super().do_GET()

    def do_POST(self):
        self.pause()
        with contextlib.suppress(BrokenPipeError, ConnectionResetError):
            super().do_POST()


def gateway(stack):
    server = stack.enter_context(http.server.ThreadingHTTPServer(('127.0.0.1', 0), HeldGateway))
    server.events = []
    server.hold, server.entered = None, threading.Event()
    threading.Thread(target=server.serve_forever, daemon=True).start()
    stack.callback(server.shutdown)
    return server


def prepare(stack, binary, mode, section='model'):
    old, new = gateway(stack), gateway(stack)
    root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix='tot-credential-cas-')))
    cfg = root / 'global'
    cfg.mkdir()
    config = cfg / 'config.toml'
    raw = '[model]\nendpoint = ' + json.dumps(url(old)) + '\nmodel = "local-fixture"\napi_key = ""\n'
    if section != 'model':
        raw += f'[{section}]\nendpoint = {json.dumps(url(old))}\napi_key = ""\n'
    config.write_text(raw)

    def launch(name):
        # Each process has an independent HOME/data/workspace but precisely
        # the same global config/sidecar inode. No --endpoint/--model flags.
        home = root / name
        home.mkdir()
        (home / 'workspace').mkdir()
        (home / 'config').symlink_to(cfg, target_is_directory=True)
        p = SettingsPane(home, binary, None, mode, reuse=True)
        stack.callback(p.cleanup)
        p.ready()
        return p

    return old, new, config, launch


def read(config, section='model'):
    return tomllib.loads(config.read_text())[section]


def marked(gateway):
    return sum(int(e['old_bearer']) for e in gateway.events)


def masked(pane):
    assert KEY_A.encode() not in pane.out, 'fixture credential echoed in UI frames'


def close_after_error(p):
    p.tx(b'\x1b')
    p.wait(lambda: not p.shown('Settings · model.endpoint'), 'return to settings after rejected edit')
    p.close_settings()


def stale_key(binary, mode, section, red):
    with contextlib.ExitStack() as stack:
        old, new, config, launch = prepare(stack, binary, mode, section)
        a = launch('A')
        a.wait(lambda: bool(old.events), 'A startup reached old destination')
        popup(a, section + '.api_key')
        a.paste(KEY_A)
        a.wait(lambda: a.shown('replacement entered'), 'masked key draft at A')
        assert not read(config, section).get('api_key')
        b = launch('B')
        popup(b, section + '.endpoint')
        edit(b, url(new))
        b.wait(lambda: read(config, section)['endpoint'] == url(new), 'B saved another destination')
        b.wait(lambda: not b.shown('Settings · ' + section + '.endpoint'), 'B save finished')
        after_b = config.read_bytes()
        assert not read(config, section).get('api_key') and marked(new) == 0
        a.tx(b'\r')
        if red:
            a.wait(lambda: read(config, section).get('api_key') == KEY_A, 'old-version stale key persisted')
            assert read(config, section)['endpoint'] == url(new)
            a.wait(lambda: marked(old) > 0, 'real authenticated requests to intended endpoint')
        else:
            a.wait(lambda: a.shown('different saved destination'), 'stale destination rejected before probing')
            assert config.read_bytes() == after_b and a.shown('replacement entered')
        flush(a, .08); flush(b, .08)
        masked(a); masked(b)
        assert marked(new) == 0
        if section == 'model':
            n = len(new.events)
            c = launch('restart')
            c.wait(lambda: len(new.events) > n, 'no-flags restart connected to saved model destination')
            if red:
                c.wait(lambda: marked(new) > 0, 'old-version restart forwarded key to wrong destination')
            flush(c, .15)
            assert (marked(new) > 0) == red
            masked(c)
        print(json.dumps({'frontend': mode, 'case': section + '-stale-key', 'expected_red': red,
                          'old_bearer_wrong_destination': marked(new), 'shared_global_file': True,
                          'no_cli_endpoint_override': True}), flush=True)


def stale_reset(binary, mode):
    with contextlib.ExitStack() as stack:
        old, new, config, launch = prepare(stack, binary, mode)
        a, b = launch('A'), launch('B')
        popup(a, 'model.api_key')
        popup(b, 'model.endpoint'); edit(b, url(new))
        b.wait(lambda: read(config)['endpoint'] == url(new), 'B saves endpoint')
        b.wait(lambda: not b.shown('Settings · model.endpoint'), 'B endpoint saved')
        b.close_settings()
        popup(b, 'model.api_key'); edit(b, KEY_A)
        b.wait(lambda: read(config).get('api_key') == KEY_A, 'B saves its own destination key')
        b.wait(lambda: not b.shown('Settings · model.api_key'), 'B key saved')
        before = config.read_bytes()
        a.tx(b'\x12')  # Ctrl+R reset, against the old destination in A.
        a.wait(lambda: a.shown('different saved destination'), 'A stale reset rejected')
        assert config.read_bytes() == before and marked(old) == 0
        count = marked(new)
        c = launch('restart')
        c.wait(lambda: marked(new) > count, 'B key survives stale reset and authenticates on restart')
        masked(a); masked(b); masked(c)
        print(json.dumps({'frontend': mode, 'case': 'stale-reset', 'rejected': True, 'new_destination_key_preserved': True}), flush=True)


def race_endpoint(binary, mode):
    with contextlib.ExitStack() as stack:
        old, new, config, launch = prepare(stack, binary, mode)
        a, b = launch('A'), launch('B')
        popup(b, 'model.api_key')
        b.paste(KEY_A)
        b.wait(lambda: b.shown('replacement entered'), 'B stages key before the real held race')
        popup(a, 'model.endpoint')
        new.hold = threading.Event()
        stack.callback(new.hold.set)
        edit(a, url(new))
        a.wait(lambda: new.entered.is_set() and a.shown('not saved yet'), 'visible pending check and held target')
        # A's preflight passed with no saved key. B changes the bound field
        # while A is genuinely waiting for readiness IO, not a synthetic race.
        b.tx(b'\r')
        b.wait(lambda: read(config).get('api_key') == KEY_A, 'B inserted its key during held check')
        b.wait(lambda: not b.shown('Settings · model.api_key'), 'B saved old endpoint key')
        assert read(config)['endpoint'] == url(old)
        after_b = config.read_bytes()
        new.hold.set(); new.hold = None
        a.wait(lambda: a.shown('Credential destination changed'), 'CAS rejects post-preflight key write')
        assert config.read_bytes() == after_b
        # Confirm old runtime still handles a real user turn and no foreign
        # request receives the key. The rejected editor is kept for correction.
        close_after_error(a)
        before = len(old.events)
        a.tx(b'Explain the local fixture\r')
        a.wait(lambda: any(e['route'].endswith('/chat/completions') and not e['old_bearer']
                           for e in old.events[before:]), 'A still uses original keyless runtime')
        assert marked(new) == 0 and read(config)['endpoint'] == url(old)
        count = marked(old)
        c = launch('restart')
        c.wait(lambda: marked(old) > count, 'restart retains intended saved credential')
        masked(a); masked(b); masked(c)
        print(json.dumps({'frontend': mode, 'case': 'endpoint-cas-while-held', 'rejected': True,
                          'old_runtime_kept': True, 'old_bearer_wrong_destination': 0}), flush=True)


def cancel(binary, mode, gesture):
    with contextlib.ExitStack() as stack:
        old, new, config, launch = prepare(stack, binary, mode)
        a = launch('A')
        original = config.read_bytes()
        popup(a, 'model.endpoint')
        new.hold = threading.Event()
        stack.callback(new.hold.set)
        edit(a, url(new))
        a.wait(lambda: new.entered.is_set() and a.shown('not saved yet'), 'held credential check')
        start = time.monotonic()
        a.tx(b'\x1b' if gesture == 'Esc' else b'\x03')
        a.wait(lambda: a.shown('Credential check cancelled'), gesture + ' cancels before held provider answers', timeout=2)
        ms = (time.monotonic() - start) * 1000
        new.hold.set(); new.hold = None
        flush(a, .3)
        assert config.read_bytes() == original
        assert a.shown('Settings · model.endpoint') and a.shown(url(new))
        # A second explicit Save can succeed: cancellation revokes the prior
        # generation, not the user's draft or every future connection.
        a.tx(b'\r')
        a.wait(lambda: read(config)['endpoint'] == url(new), 'retry saved corrected destination')
        a.wait(lambda: not a.shown('Settings · model.endpoint'), 'retry finished')
        assert marked(new) == 0
        print(json.dumps({'frontend': mode, 'case': 'cancel-retry', 'gesture': gesture, 'cancel_ms': round(ms, 2),
                          'old_runtime_kept_until_retry': True}), flush=True)


def click_any(p, label):
    p.wait(lambda: p.shown(label), label)
    if p.native:
        node, props = next((i, props) for i, (_, props) in p.nodes.items()
                           if label in props.get('text', '') and props.get('actions', {}).get('click'))
        p.ev({'id': node, 'ev': 'action', 'act': props['actions']['click']})
    else:
        y, row = next((i, r) for i, r in enumerate(p.screen.display) if label in r)
        x = row.index(label) + 1
        p.tx(f'\x1b[<0;{x};{y+1}M\x1b[<0;{x};{y+1}m'.encode())


def wizard(binary, mode):
    with contextlib.ExitStack() as stack:
        old, new, config, launch = prepare(stack, binary, mode)
        a, b = launch('A'), launch('B')
        a.tx(b'/login setup\r')
        click_any(a, 'Credential:')
        click_any(a, 'Enter a new API key')
        a.wait(lambda: a.shown('characters stay hidden'), 'masked credential editor')
        a.paste(KEY_A); a.tx(b'\r')
        click_any(a, 'Test connection & choose model')
        a.wait(lambda: a.shown('1/1 models'), 'model list is actually rendered')
        # Model row is selected by default, not the same model text in the footer.
        a.tx(b'\r')
        click_any(a, 'Review connection')
        a.wait(lambda: a.shown('Connect and save'), 'explicit review')
        assert marked(old) > 0 and not read(config).get('api_key')
        popup(b, 'model.endpoint'); edit(b, url(new))
        b.wait(lambda: read(config)['endpoint'] == url(new), 'second session endpoint saved')
        after_b = config.read_bytes()
        click_any(a, 'Connect and save')
        a.wait(lambda: a.shown('Credential destination changed'), 'wizard rejects stale tested binding')
        assert config.read_bytes() == after_b and marked(new) == 0
        masked(a); masked(b)
        print(json.dumps({'frontend': mode, 'case': 'wizard-tested-binding-cas', 'rejected': True}), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary')
    parser.add_argument('--expect-red', action='store_true')
    args = parser.parse_args()
    binary = str(Path(args.binary).resolve())
    # Avoid ambient proxies even when the runner's environment provides one.
    os.environ['NO_PROXY'] = '127.0.0.1,localhost'
    for mode in ('classic', 'tern'):
        stale_key(binary, mode, 'model', args.expect_red)
        if not args.expect_red:
            stale_key(binary, mode, 'vision', False)
            stale_key(binary, mode, 'omni', False)
            stale_reset(binary, mode)
            race_endpoint(binary, mode)
            cancel(binary, mode, 'Esc')
            cancel(binary, mode, 'Ctrl+C')
            wizard(binary, mode)


if __name__ == '__main__':
    main()
