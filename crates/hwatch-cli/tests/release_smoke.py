"""Run after cargo build --release -p hwatch-cli. Uses an isolated home."""
import os, tempfile, time, subprocess as sp, json, sys, pathlib, statistics, shlex
with tempfile.TemporaryDirectory() as d:
    env = dict(os.environ, HWATCH_HOME=d, ANTIGRAVITY_GEMINI_DIR=d + '/fake')
    exe = str(pathlib.Path(__file__).resolve().parents[3] / 'target' / 'release' / ('hwatch.exe' if os.name == 'nt' else 'hwatch'))

    def run(args, data):
        start = time.perf_counter_ns()
        o = sp.run([exe, 'shim', 'agy', *args], input=data, env=env, capture_output=True, timeout=5)
        elapsed = (time.perf_counter_ns() - start) / 1000000.0
        assert (o.returncode, o.stderr) == (0, b''), o
        return (elapsed, o.stdout)
    values = []
    for i in range(31):
        t, b = run(['hook'], b'{"hookEventName":"PreInvocation","conversationId":"s"}')
        assert b == b'{}'
        values.append(t)
    print('first,min,median,p95,max', values[0], min(values), statistics.median(values), sorted(values)[29], max(values), 'stdout', b)
    root = pathlib.Path(d) / '.harness-watch'
    root.mkdir(exist_ok=True)
    quote = sp.list2cmdline if os.name == 'nt' else shlex.join
    (root / 'chains.json').write_text(json.dumps({'agy-default': quote([sys.executable, '-c', 'import sys;sys.stdout.buffer.write(sys.stdin.buffer.read())'])}))
    data = b'\xef\xbb\xbf{"conversation_id":"s"}\r\n'
    t, b = run(['statusline', '--chain-profile', 'agy-default'], data)
    assert b == data, b
    print('statusline bytes', len(b), b)

    def command(*a):
        return sp.run([exe, *a], env=env, capture_output=True, timeout=5, check=True)
    settings = pathlib.Path(d) / 'fake' / 'antigravity-cli' / 'settings.json'
    settings.parent.mkdir(parents=True)
    settings.write_text(json.dumps({'statusLine': {'command': 'echo before'}}))
    command('install', 'agy')
    settings.write_text(json.dumps({'statusLine': {'command': 'echo after'}}))
    daemon = sp.Popen([exe, 'daemon', '--foreground'], env=env, stdout=sp.PIPE)
    try:
        for _ in range(100):
            if 'chain-profile' in settings.read_text():
                break
            time.sleep(0.05)
        assert json.loads((root / 'chains.json').read_text())['agy-default'] == 'echo after'
        watch = sp.Popen([exe, 'watch', '--json'], env=env, stdout=sp.PIPE)
        try:
            time.sleep(0.4)
            t, b = run(['hook', 'PreInvocation'], b'{"conversationId":"test"}')
            assert b == b'{}'
            time.sleep(0.3)
            watch.kill()
            lines = watch.communicate(timeout=3)[0].splitlines()
            print('watch', [(json.loads(x)['seq'], json.loads(x)['global_state']) for x in lines])
            assert len(lines) > 1 and json.loads(lines[-1])['global_state'] == 'thinking'
        finally:
            if watch.poll() is None:
                watch.kill()
            watch.wait()
    finally:
        daemon.kill()
        daemon.wait()
    command('install', 'agy', '--uninstall')
    assert json.loads(settings.read_text())['statusLine']['command'] == 'echo after'
    print('daemon startup repair and restore ok')
