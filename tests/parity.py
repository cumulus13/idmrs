#!/usr/bin/env python3
"""Differential test: pyidm's AgentServer vs idmrs' AgentServer, same requests, same IDM logs.

    cargo build --example mock_agent && cargo build
    python3 tests/parity.py /path/to/pyidm        (needs envdot, configset, make_colors)
"""
import http.client, json, os, signal, socket, subprocess, sys, tempfile, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PYIDM = os.path.abspath(sys.argv[1])
TMP = tempfile.mkdtemp()
fails, total = [], 0

PY_AGENT = r'''
import sys; sys.path.insert(0, %r)
from idm.server import AgentServer
from idm.watcher import LogWatcher
class Mock:
    last_error = None
    def download(self, link, **kw):
        if 'fail' in link:
            self.last_error = 'IDM rejected the link'; return False
        return True
a = sys.argv[1:]
AgentServer(Mock(), port=int(a[0]), watcher=LogWatcher(log_dir=a[1], interval=0.2),
            jobs_file=a[2] or None, token=a[3] if len(a) > 3 else None).serve()
''' % PYIDM

def free_port():
    s = socket.socket(); s.bind(('127.0.0.1', 0)); p = s.getsockname()[1]; s.close(); return p

class Agent:
    def __init__(self, kind, jobs='', token=None, logs=None):
        self.kind, self.port = kind, free_port()
        self.logs = logs or tempfile.mkdtemp(dir=TMP)
        cmd = [sys.executable, '-c', PY_AGENT] if kind == 'py' else [ROOT + '/target/debug/examples/mock_agent']
        cmd += [str(self.port), self.logs, jobs] + ([token] if token else [])
        self.p = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=sys.stderr)
        for _ in range(100):
            try:
                socket.create_connection(('127.0.0.1', self.port), 0.1).close(); return
            except OSError:
                time.sleep(0.05)
        raise SystemExit(kind + ' agent did not start')

    def req(self, method, path, body=None, headers=None):
        c = http.client.HTTPConnection('127.0.0.1', self.port, timeout=5)
        h = dict(headers or {})
        if isinstance(body, (dict, list)):
            body = json.dumps(body); h.setdefault('Content-Type', 'application/json')
        c.request(method, path, body, h)
        r = c.getresponse(); data = r.read(); c.close()
        try:
            data = json.loads(data)
        except ValueError:
            data = 'non-json'
        return r.status, data

    def log(self, name, text, append=True):
        with open(os.path.join(self.logs, name), 'a' if append else 'w') as f:
            f.write(text)

    def stop(self, sig=signal.SIGKILL):
        self.p.send_signal(sig); self.p.wait()

def same(label, a, b):
    global total
    total += 1
    if a != b:
        fails.append(label)
        print('DIFF %s\n   py: %s\n   rs: %s' % (label, a, b))

def view(v):
    d = v.get('download')
    return (v['url'], v['status'], v['state'], v['error'],
            None if d is None else (d['state'], d['speed'], d['downloaded'], os.path.basename(d['saveas'] or '')))

# 1. validation, routing, auth
for token in (None, 'S3cret'):
    py, rs = Agent('py', token=token), Agent('rs', token=token)
    auth = {'X-Token': token} if token else {}
    J = {'Content-Type': 'application/json'}
    cases = [('POST', '/send', b, J) for b in (
        '[]', '{}', '{"urls":"x"}', '{"url":5}', '{"url":"file:///etc/passwd"}', '{"url":"http://"}',
        '{"url":"http://a","confirm":"yes"}', '{"url":"http://a","path":1}', '{"url":"http://a","cookie":[1]}',
        json.dumps({'urls': ['http://a/%d' % i for i in range(501)]}))]
    cases += [('POST', '/send', '{"url":"http://a/x"}', {'Content-Type': 'text/plain'}),
              ('POST', '/send', None, J), ('POST', '/send', 'x' * (1024 * 1024 + 1), J),
              ('POST', '/nope', '{}', J), ('GET', '/nope', None, {}), ('GET', '/jobs/zz', None, {}),
              ('GET', '/jobs', None, {}), ('DELETE', '/jobs/zz', None, {}), ('DELETE', '/x', None, {}),
              ('POST', '/jobs/clear', '{}', J)]
    for i, (m, p, b, h) in enumerate(cases):
        same('case %d %s %s token=%s' % (i, m, p, bool(token)),
             py.req(m, p, b, {**h, **auth}), rs.req(m, p, b, {**h, **auth}))
    for h in ({}, {'Host': 'evil.example'}, {'Origin': 'http://evil.example'}, {'X-Token': 'bad'},
              {'Authorization': 'Bearer S3cret'}, {'Host': 'localhost:1'}, {'Host': '[::1]:1'}):
        same('auth %s token=%s' % (h, bool(token)), py.req('GET', '/jobs', headers=h)[0], rs.req('GET', '/jobs', headers=h)[0])
    py.stop(); rs.stop()

# 2. job lifecycle driven by identical IDM logs
py, rs = Agent('py'), Agent('rs')
names = ['a', 'b', 'c', 'd', 'fail', 'e']
ids = {}
for ag in (py, rs):
    code, r = ag.req('POST', '/send', {'urls': ['http://h/%s.bin' % n for n in names[:-1]]})
    code2, r2 = ag.req('POST', '/add', {'url': 'http://h/e.bin'})
    same('send code ' + ag.kind, (202, 202, 5, 1), (code, code2, r['queued'], r2['queued']))
    ids[ag.kind] = dict(zip(names, r['jobs'] + r2['jobs']))

def compare(step, wait=0.8):
    time.sleep(wait)
    for n in names:
        same('%s job %s' % (step, n), view(py.req('GET', '/jobs/' + ids['py'][n])[1]),
             view(rs.req('GET', '/jobs/' + ids['rs'][n])[1]))
    def dl(ag):
        return sorted((i['url'] or '', i['state'], i['speed'] or 0, i['downloaded'] or 0, i['log'])
                      for i in ag.req('GET', '/downloads')[1]['downloads'])
    same(step + ' /downloads', dl(py), dl(rs))

def both(name, text):
    for ag in (py, rs):
        ag.log(name, text.replace('@DIR', ag.logs))

compare('sent', 0.5)
for i, n in enumerate('abcd'):
    both('%d.log' % i, 'Adding file Url http://h/%s.bin to file @DIR/%s.bin\n' % (n, n))
compare('added')
for i in range(4):
    both('%d.log' % i, 'time 1, speed 100, downl 5000\n')
compare('downloading')
both('0.log', 'Rename temp file\n'); both('1.log', 'Cancel by user.\n')
both('2.log', 'This is the last chunk. End rebuilding.\n'); both('3.log', 'Connecting...\n')
compare('finishing/cancelled/error/connecting')
both('0.log', 'Download complete.\n'); both('1.log', 'Connecting...\n'); both('2.log', 'time 2, speed 9, downl 6000\n')
compare('complete/resumed/progress')
both('3.log', 'time 3, speed 1, downl 7')          # half line: must be held back
compare('half line', 0.3)
for ag in (py, rs):                                 # IDM deletes logs: c has its output file, d has not
    open(os.path.join(ag.logs, 'c.bin'), 'w').write('data')
    os.remove(os.path.join(ag.logs, '2.log')); os.remove(os.path.join(ag.logs, '3.log'))
compare('logs deleted')
same('clear', py.req('POST', '/jobs/clear', {}), rs.req('POST', '/jobs/clear', {}))
same('list after clear', [view(v) for v in py.req('GET', '/jobs')[1]['jobs']],
     [view(v) for v in rs.req('GET', '/jobs')[1]['jobs']])
same('delete', py.req('DELETE', '/jobs/' + ids['py']['b'])[0], rs.req('DELETE', '/jobs/' + ids['rs']['b'])[0])
py.stop(); rs.stop()

# 3. persistence: a jobs.json written by one implementation is restored by the other
for writer, reader in (('py', 'rs'), ('rs', 'py'), ('py', 'py'), ('rs', 'rs')):
    jobs = os.path.join(tempfile.mkdtemp(dir=TMP), 'jobs.json')
    w = Agent(writer, jobs)
    w.req('POST', '/send', {'urls': ['http://h/p.bin', 'http://h/fail.bin'], 'password': 'TOPSECRET', 'cookie': 'c=1'})
    time.sleep(1.5); w.stop()
    text = open(jobs).read()
    same('no secrets on disk %s' % writer, False, 'TOPSECRET' in text or 'c=1' in text)
    r = Agent(reader, jobs, logs=w.logs)
    got = sorted((v['url'], v['status'], v['state'], v['error']) for v in r.req('GET', '/jobs')[1]['jobs'])
    same('restore %s->%s' % (writer, reader), got,
         [('http://h/fail.bin', 'failed', 'failed', 'IDM rejected the link'), ('http://h/p.bin', 'done', 'sent', None)])
    r.stop()

# 4. cross client/server: idmrs CLI against pyidm, pyidm client against idmrs
py, rs = Agent('py'), Agent('rs')
cli = subprocess.run([ROOT + '/target/debug/idmrs', '-A', '127.0.0.1:%d' % py.port, 'http://h/cli.bin', '-ua', 'UA'],
                     capture_output=True, text=True, timeout=20)
same('rust CLI -> python agent', (0, 'http://h/cli.bin'),
     (cli.returncode, py.req('GET', '/jobs')[1]['jobs'][0]['url']))
w = subprocess.Popen([ROOT + '/target/debug/idmrs', '-A', '127.0.0.1:%d' % py.port, '-w', 'http://h/w.bin',
                      '--timeout', '20'], stdout=subprocess.PIPE, text=True)
time.sleep(1); py.log('w.log', 'Url http://h/w.bin\nDownload complete.\n')
out = w.communicate(timeout=30)[0]
same('rust CLI --wait', (0, True), (w.returncode, '[complete] http://h/w.bin' in out))
sys.path.insert(0, PYIDM)
from idm.server import AgentClient, AgentError
c = AgentClient('127.0.0.1:%d' % rs.port)
jid = c.send('http://h/pyc.bin')
time.sleep(0.5)
same('python client -> rust agent', 'sent', c.state(jid[0]))
rs.log('p.log', 'Url http://h/pyc.bin\nDownload complete.\n')
same('python wait', 'complete', c.wait(jid, timeout=20)[jid[0]]['state'])
same('python clear', 1, c.clear())
py.stop(); rs.stop()

print('\n%d checks, %d different' % (total, len(fails)))
sys.exit(1 if fails else 0)
