#!/usr/bin/env python3
"""Run the release binary against a disposable Linux Zotero 11 on its own Xvfb."""

import argparse
import configparser
import contextlib
import http.client
import json
import os
from pathlib import Path
import queue
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor


TARGET = Path(__file__).resolve().parents[1] / 'target'
BINARY = TARGET / 'release/zotero-lsp'
ITEMS = '/api/users/0/items'
SELECT = 'zotero://select/library/items/CNPAPER2'
PDF = 'zotero://open-pdf/library/items/PDFABCDE'
PAGE = PDF + '?page=1&annotation=ANNABCDE'
EXTRA = '阅读阶段: 精读\n评分: 4/5\n短评: 方法: 可复现'
PAPER = '深度学习的昨天、今天和明天'
DOC = '---\nbibliography: "refs file.bib"\n---\n[@yu2013; @vaswani2017]\n@yu2013\n@missing\n' + PAGE


def make_pdf(path):
    # A real one-page PDF with a text layer and a highlightable first line.
    stream = b'BT /F1 14 Tf 50 655 Td (Reproducible methods) Tj ET\n'
    objects = [
        b'<< /Type /Catalog /Pages 2 0 R >>',
        b'<< /Type /Pages /Count 1 /Kids [3 0 R] >>',
        b'<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] '
        b'/Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>',
        b'<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>',
        b'<< /Length %d >>\nstream\n' % len(stream) + stream + b'endstream',
    ]
    with path.open('wb') as pdf:
        pdf.write(b'%PDF-1.4\n')
        offsets = []
        for i, obj in enumerate(objects, 1):
            offsets.append(pdf.tell())
            pdf.write(b'%d 0 obj\n' % i + obj + b'\nendobj\n')
        xref = pdf.tell()
        pdf.write(b'xref\n0 6\n0000000000 65535 f \n')
        for offset in offsets:
            pdf.write(b'%010d 00000 n \n' % offset)
        pdf.write(b'trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n%d\n%%%%EOF\n' % xref)


def fixtures(root):
    pdf = root / 'methods.pdf'
    make_pdf(pdf)
    authors = ['余凯', '贾磊', '陈雨强', '徐伟']
    english = ['Ashish Vaswani', 'Noam Shazeer', 'Niki Parmar', 'Jakob Uszkoreit',
               'Llion Jones', 'Aidan N. Gomez', 'Łukasz Kaiser', 'Illia Polosukhin']
    return [
        dict(key='CNPAPER2', itemType='journalArticle', citationKey='yu2013', title=PAPER,
             creators=[dict(creatorType='author', name=name) for name in authors],
             date='2013', publicationTitle='计算机研究与发展', volume='50', issue='9',
             pages='1799-1804', extra=EXTRA, tags=[{'tag': '神经网络'}]),
        dict(key='ENPAPER2', itemType='conferencePaper', citationKey='vaswani2017',
             title='Attention Is All You Need', date='2017', tags=[{'tag': 'Transformer'}],
             creators=[dict(creatorType='author', name=name) for name in english],
             proceedingsTitle='Advances in Neural Information Processing Systems 30',
             extra='Reading stage: Reviewed\nRating: 4/5'),
        dict(key='NTABCDE2', itemType='note', parentItem='CNPAPER2', note='<p>中文笔记</p>'),
        dict(key='PDFABCDE', itemType='attachment', parentItem='CNPAPER2', title='Methods',
             linkMode='linked_file', path=str(pdf), contentType='application/pdf'),
        dict(key='ANNABCDE', itemType='annotation', parentItem='PDFABCDE',
             annotationType='highlight', annotationColor='#ffd400', annotationPageLabel='1',
             annotationSortIndex='00000|000000|00120', annotationText='Reproducible methods',
             annotationComment='复现实验', annotationPosition=json.dumps({
                 'pageIndex': 0, 'rects': [[50, 651, 195, 669]],
             })),
    ]


def window(*args):
    return subprocess.check_output(['xdotool', *args], text=True, timeout=12).strip()


def owns_listener(pid, port):
    # Never send an authorization or a fixture to a process that won a port race.
    proc = Path('/proc') / str(pid)
    for table in ('tcp', 'tcp6'):
        path = proc / 'net' / table
        if not path.exists():
            continue
        for line in path.read_text().splitlines()[1:]:
            fields = line.split()
            if fields[3] == '0A' and int(fields[1].split(':')[1], 16) == port:
                for fd in (proc / 'fd').iterdir():
                    with contextlib.suppress(FileNotFoundError):
                        if os.readlink(fd) == f'socket:[{fields[9]}]':
                            return True
    return False


class Desktop:
    def __init__(self, root, app, port):
        self.port = port
        self.server_id = None
        profile, data = root / 'profile', root / 'data'
        profile.mkdir()
        data.mkdir()
        prefs = {
            'extensions.zotero.httpServer.enabled': True,
            'extensions.zotero.httpServer.localAPI.enabled': True,
            'extensions.zotero.httpServer.port': port,
            'extensions.zotero.useDataDir': True,
            'extensions.zotero.dataDir': str(data),
            'extensions.zotero.firstRun2': False,
            'extensions.zotero.firstRunGuidance': False,
            'extensions.zotero.sync.autoSync': False,
            'extensions.zotero.automaticScraperUpdates': False,
            'extensions.zoteroOpenOfficeIntegration.skipInstallation': True,
            'extensions.zotero.debug.log': True,
            'extensions.zotero.debug.level': 5,
            'intl.locale.requested': 'en-US',
            'app.update.auto': False,
        }
        (profile / 'user.js').write_text(''.join(
            f'user_pref({json.dumps(k)}, {json.dumps(v)});\n' for k, v in prefs.items()
        ), encoding='utf-8')
        self.trace = root / 'desktop.log'
        with self.trace.open('wb') as log:
            self.proc = subprocess.Popen([
                app / 'zotero-bin', '-app', app / 'app/application.ini', '-no-remote',
                '-new-instance', '-profile', profile, '-ZoteroDebugText',
            ], stdout=log, stderr=subprocess.STDOUT, start_new_session=True)

    def request(self, path, body=None, key=None):
        headers = {'Content-Type': 'application/json'}
        if self.server_id:
            headers['Zotero-Server-ID'] = self.server_id
        if body is not None:
            assert self.server_id and owns_listener(self.proc.pid, self.port)
            if key:
                headers['Zotero-API-Key'] = key
            body = json.dumps(body)
        with contextlib.closing(http.client.HTTPConnection('127.0.0.1', self.port, timeout=18)) as conn:
            conn.request('GET' if body is None else 'POST', path, body, headers)
            response = conn.getresponse()
            data = response.read()
            if response.status != 200:
                raise RuntimeError(f'{path}: HTTP {response.status}')
            return response.headers, json.loads(data)

    def ready(self):
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError(f'Zotero exited prematurely: {self.proc.returncode}')
            if owns_listener(self.proc.pid, self.port):
                headers, records = self.request(ITEMS + '?limit=1')
                assert records == [] and headers['Total-Results'] == '0', 'Expected a fresh library'
                self.server_id = headers['Zotero-Server-ID']
                self.main = self.find_window('Zotero')
                return
            time.sleep(0.1)
        raise TimeoutError('Isolated Zotero HTTP listener not ready')

    def find_window(self, name):
        return window('search', '--sync', '--onlyvisible', '--all', '--pid', str(self.proc.pid),
                      '--name', name).splitlines()[0]

    def insert(self, records):
        # Only the fixture writer uses POST. Accept a single write on this private
        # Xvfb, never "Always Allow"; the language server receives no API key.
        with ThreadPoolExecutor(max_workers=1) as pool:
            pending = pool.submit(self.request, '/api/local/authorize', {'appName': 'Zotero LSP fixture'})
            prompt = self.find_window('^Local API Authorization$')
            geo = dict(line.split('=', 1) for line in
                       window('getwindowgeometry', '--shell', prompt).splitlines())
            window('windowfocus', '--sync', prompt, 'mousemove', '--window', prompt,
                   str(int(geo['WIDTH']) - 54), str(int(geo['HEIGHT']) - 24), 'click', '1')
            _, auth = pending.result()
        assert auth['remember'] is False
        headers, result = self.request(ITEMS, [dict(r, version=0) for r in records], auth['key'])
        assert not result['failed'], result['failed']
        assert len(result['successful']) == len(records)
        return int(headers['Last-Modified-Version'])

    def quit(self):
        window('windowfocus', '--sync', self.main, 'key', 'ctrl+q')
        assert self.proc.wait(20) == 0
        with socket.socket() as sock:
            assert sock.connect_ex(('127.0.0.1', self.port)) != 0

    def cleanup(self):
        if self.proc.poll() is None:
            os.killpg(self.proc.pid, signal.SIGTERM)
            try:
                self.proc.wait(8)
            except subprocess.TimeoutExpired:
                os.killpg(self.proc.pid, signal.SIGKILL)
                self.proc.wait()


class Client:
    def __init__(self, proc, uri):
        self.proc = proc
        self.document = {'uri': uri}
        self.seq = 0
        self.frames = queue.Queue()
        threading.Thread(target=self.read_frames, daemon=True).start()

    def read_frames(self):
        try:
            while line := self.proc.stdout.readline():
                assert line.startswith(b'Content-Length: '), line
                length = int(line.split(b':')[1])
                while (line := self.proc.stdout.readline()) != b'\r\n':
                    assert line.startswith(b'Content-Type:'), line
                self.frames.put(json.loads(self.proc.stdout.read(length)))
        finally:
            self.frames.put(None)

    def next(self):
        frame = self.frames.get(timeout=15)
        assert frame is not None, 'Premature EOF from zotero-lsp'
        return frame

    def send(self, method, params=None, **fields):
        frame = dict(jsonrpc='2.0', method=method, params=params, **fields)
        body = json.dumps(frame, ensure_ascii=False).encode()
        self.proc.stdin.write(b'Content-Length: %d\r\n\r\n' % len(body) + body)
        self.proc.stdin.flush()

    def request(self, method, params=None):
        self.seq += 1
        self.send(method, params, id=self.seq)
        while True:
            frame = self.next()
            if frame.get('id') == self.seq:
                assert 'error' not in frame, frame
                return frame['result']

    def at(self, method, line=None, col=None, **fields):
        params = dict(textDocument=self.document, **fields)
        if line is not None:
            params['position'] = dict(line=line, character=col)
        return self.request('textDocument/' + method, params)

    def warnings(self, version):
        while True:
            message = self.next()
            if message.get('method') != 'textDocument/publishDiagnostics':
                continue
            params = message['params']
            assert params['uri'] == self.document['uri'] and params['version'] == version
            warnings = params['diagnostics']
            if version == 1 and not warnings:
                continue  # didOpen can precede completion of the initial HTTP fetch.
            if version != 2:
                assert len(warnings) == 1 and warnings[0]['severity'] == 2, warnings
                assert 'missing' in warnings[0]['message'] and warnings[0]['range']['start']['line'] == 5
            return

    def change(self, version, text):
        self.send('textDocument/didChange', dict(textDocument=dict(self.document, version=version),
                                                 contentChanges=[{'text': text}]))
        self.warnings(version)

    def hover(self, line, col):
        return self.at('hover', line, col)['contents']['value']


@contextlib.contextmanager
def client(root, endpoint, offline=False):
    cache = root / 'snapshot.json'
    err = root / ('offline.log' if offline else 'online.log')
    with err.open('wb') as log, subprocess.Popen([
        BINARY, '--endpoint', endpoint, '--cache', cache, '--refresh-seconds', '0',
    ], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log) as proc:
        try:
            rpc = Client(proc, (root / 'paper.md').as_uri())
            init = rpc.request('initialize', {'capabilities': {}, 'processId': os.getpid()})
            caps = init['capabilities']
            assert init['serverInfo']['version'] == subprocess.check_output([BINARY, '--version'], text=True).split()[1]
            assert caps['positionEncoding'] == 'utf-16'
            assert {'zotero.openPdf', 'zotero.openItem'} <= set(caps['executeCommandProvider']['commands'])
            rpc.send('initialized', {})
            rpc.send('textDocument/didOpen', {'textDocument': dict(rpc.document, languageId='markdown', version=1, text=DOC)})
            rpc.warnings(1)
            yield rpc
            rpc.request('shutdown')
            rpc.send('exit')
            assert proc.wait(10) == 0
        finally:
            if proc.poll() is None:
                proc.kill()
    stderr = err.read_text()
    assert 'panic' not in stderr.lower(), stderr
    if offline:
        assert 'sync failed' in stderr, stderr
    else:
        assert 'sync failed' not in stderr, stderr


def verify_writing(rpc, bib):
    cases = [('昨天', 'yu2013'), ('Attention', 'vaswani2017'), ('余凯', 'yu2013'),
             ('Vaswani', 'vaswani2017'), ('神经网络', 'yu2013'), ('Transformer', 'vaswani2017')]
    prefix = '文 [@yu2013; @'
    rpc.change(2, '\n'.join(prefix + query + ']' for query, _ in cases))
    for line, (query, key) in enumerate(cases):
        end = len(prefix + query)
        edit = rpc.at('completion', line, end)['items'][0]['textEdit']
        assert edit == {'newText': key, 'range': {
            'start': {'line': line, 'character': len(prefix)},
            'end': {'line': line, 'character': end},
        }}, edit
    rpc.change(3, DOC)
    print('completion: titles, authors, tags, multi-cite edits: 6/6')
    card = rpc.hover(3, 4)
    for part in (PAPER, '余凯', '2013', '**阅读阶段:** 精读', '**评分:** 4/5',
                 '**短评:** 方法: 可复现', '**Notes:** 1', '**Annotations:** 1', SELECT, PDF):
        assert part in card, card
    print('--- hover ---\n' + card + '\n---')
    page = rpc.hover(6, 8)
    assert PAGE in page and 'Reproducible methods' in page and '复现实验' in page
    symbols = rpc.at('documentSymbol')
    assert [s['name'] for s in symbols] == ['yu2013', 'vaswani2017', 'yu2013', 'missing']
    assert '(2013) · ' + PAPER in symbols[0]['detail'] and symbols[-1]['detail'] == '[unresolved]'
    assert rpc.at('definition', 3, 4) == dict(uri=bib.as_uri(), range={
        'start': dict(line=1, character=9), 'end': dict(line=1, character=15),
    })
    assert rpc.at('definition', 5, 3) is None
    refs = rpc.at('references', 3, 4, context={'includeDeclaration': False})
    assert [ref['range']['start']['line'] for ref in refs] == [3, 4]
    assert all(ref['uri'] == rpc.document['uri'] for ref in refs)
    assert [hit['range'] for hit in rpc.at('documentHighlight', 3, 4)] == [ref['range'] for ref in refs]
    links = rpc.at('documentLink')
    assert [link['target'] for link in links] == [SELECT, SELECT.replace('CNPAPER2', 'ENPAPER2'), SELECT, PAGE]
    for line, target in [(3, PDF), (6, PAGE)]:
        pos = dict(line=line, character=4)
        actions = rpc.at('codeAction', range=dict(start=pos, end=pos), context={'diagnostics': []})
        commands = {a['command']: a['arguments'] for a in actions if 'command' in a}
        assert commands == {'zotero.openPdf': [target], 'zotero.openItem': [SELECT]}, commands
    print('symbols=4, definition=file+null, references=2, highlights=2, links=4, actions=select/pdf/page, Warning=1')
    return card


def smoke(root, app):
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        port = sock.getsockname()[1]
        assert port != 23119
    endpoint = f'http://127.0.0.1:{port}'
    bib = root / 'refs file.bib'
    bib.write_text('% @article{yu2013,}\n@article{yu2013, title={' + PAPER + '}}\n', encoding='utf-8')
    cache = root / 'snapshot.json'
    desktop = Desktop(root, app, port)
    try:
        desktop.ready()
        version = desktop.insert(fixtures(root))
        print(f'{endpoint}: fresh profile, full version={version}')
        with client(root, endpoint) as rpc:
            snapshot = json.loads(cache.read_bytes())
            assert snapshot['stamp']['version'] == version and len(snapshot['records']) == 5
            assert '**Notes:** 0' in rpc.hover(3, 14)
            updated = desktop.insert([dict(key='NTABCDE3', parentItem='ENPAPER2', itemType='note',
                                           note='<p>Incremental update</p>')])
            assert updated > version > 0
            rpc.send('textDocument/didSave', {'textDocument': rpc.document})
            rpc.warnings(1)
            assert '**Notes:** 1' in rpc.hover(3, 14)
            snapshot = json.loads(cache.read_bytes())
            assert snapshot['stamp']['version'] == updated and len(snapshot['records']) == 6
            card = verify_writing(rpc, bib)
        desktop.quit()
        trace = desktop.trace.read_text(errors='replace')
        assert not re.search(r'thread .*panicked', trace)
        assert re.search(rf'(?im)^if-modified-since-version: {version}\s*$', trace)
        assert f'since={version}' in trace and 'format=keys' in trace
        print(f'initialize + full + incremental: since={version} -> {updated}, key reconciliation; online LSP=0, Zotero=0')
    finally:
        desktop.cleanup()
    saved = cache.read_bytes()
    with client(root, endpoint, offline=True) as offline:
        assert offline.hover(3, 4) == card and '**Notes:** 1' in offline.hover(3, 14)
        assert offline.at('documentSymbol')[0]['detail'] != '[unresolved]'
    assert cache.read_bytes() == saved
    print('offline restart: connection failed, snapshot unchanged, both papers resolved, Warning=1, LSP=0; no panic')


def main():
    if not __debug__:
        raise RuntimeError('Assertions must be enabled')
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--zotero', default=shutil.which('zotero'), help='path to official Zotero 11 Linux launcher')
    args = parser.parse_args()
    if not args.zotero or not BINARY.is_file():
        parser.error('Install Zotero 11 or specify --zotero, and run cargo build --release first')
    app = Path(args.zotero).resolve().parent
    config = configparser.ConfigParser(interpolation=None)
    config.read(app / 'app/application.ini')
    version = config.get('App', 'Version', fallback='')
    if not version.startswith('11.') or not (app / 'zotero-bin').is_file():
        parser.error('Expected a Zotero 11 Linux distribution with zotero-bin and app/application.ini')
    print(f"Zotero {version} (build {config['App']['BuildID']})", flush=True)
    # The outer process owns the directory. Neither Xvfb nor the test processes
    # inherit a real HOME, existing display, D-Bus session, or LSP configuration.
    with tempfile.TemporaryDirectory(prefix='z11-', dir=TARGET) as tmp:
        root = Path(tmp)
        (root / 'run').mkdir(mode=0o700)
        env = {k: os.environ[k] for k in ('PATH', 'LD_LIBRARY_PATH') if k in os.environ}
        env.update(HOME=tmp, TMPDIR=tmp, XDG_RUNTIME_DIR=str(root / 'run'), LANG='C.UTF-8',
                   GDK_BACKEND='x11', MOZ_ENABLE_WAYLAND='0', MOZ_NO_REMOTE='1', MOZ_LEGACY_PROFILES='1')
        subprocess.run([
            'xvfb-run', '-a', '-s', '-screen 0 1280x900x24 -extension GLX', 'dbus-run-session', '--',
            sys.executable, '-u', Path(__file__).resolve(), '--isolated', app,
        ], cwd=root, env=env, check=True)
    assert not root.exists()
    print('PASS: Xvfb session ended; temporary profile, data, logs and cache removed')


if __name__ == '__main__':
    if sys.argv[1:2] == ['--isolated']:
        root = Path.cwd()
        if not __debug__ or root.parent != TARGET or not root.name.startswith('z11-') or Path.home() != root:
            raise RuntimeError('Worker requires a private test directory')
        smoke(root, Path(sys.argv[2]))
    else:
        main()
