"""The channel for commands of agents, and how their tools use it."""

import contextlib
import fcntl
import json
import os
import pty
import select
import signal
import statistics
import struct
import subprocess
import termios
import time

from run import Skip
from task_tests import labels, on_host, start, task_exec
from worktree_tests import repository

TASK = "dev.dcforge.task"
NO_ENVIRONMENT = "This worktree has no task environment. The command did not run. Create it with 'dcforge task up'."


def enable(t, folder=None):
    """What `integrate` does for a repository."""
    folder = folder or t.ws
    on_host(folder, t, "config", "dcforge.tasks", "true")
    record(t, folder)


def record(t, *folders, **settings):
    """The records of the computer for these repositories."""
    commons = [on_host(f, t, "rev-parse", "--path-format=absolute", "--git-common-dir").strip() for f in folders]
    commons = [os.path.realpath(c) for c in commons]
    repo = {"tools": ["claude"], "dockerPath": t.options.docker_path, "dockerHost": None, "dockerContext": None, **settings}
    config = t.env["DCFORGE_CONFIG_DIR"]
    t.write({f"{config}/repos.json": {"version": 1, "repos": {c: repo for c in commons}},
             f"{config}/enabled": "".join(f"{c}\n" for c in commons)})


def ready(t, configure=None, **config):
    """A linked worktree with an environment."""
    main = repository(t)
    (configure or t.image)(**config)
    enable(t)
    t.cli("task up").ok()
    return main


def channel(t, script, *options, cwd=None, **kwargs):
    return t.sh(t.options.ours, "bridge", "exec", *options, "--", script, cwd=cwd or t.ws, **kwargs)


def channel_start(t, script, **kwargs):
    kwargs = {"stdin": subprocess.DEVNULL, "stdout": subprocess.PIPE, "stderr": subprocess.PIPE, **kwargs}
    return subprocess.Popen([t.options.ours, "bridge", "exec", "--", script], cwd=t.ws, env=t.env, text=True, **kwargs)


def did_not_run(result, code=125):
    assert result.code == code and "The command did not run." in result.err, vars(result)
    assert "dcforge: " in result.err, result.err


def test_channel_output(t):
    ready(t)
    script = "seq 1 200000 | tee /dev/stderr; exit 7"
    result = channel(t, script)
    expected = "".join(f"{i}\n" for i in range(1, 200001))
    assert result.code == 7 and result.out == expected and result.err == expected, (result.code, len(result.out), len(result.err))
    result = channel(t, "printf 'a\\0b'; printf 'c' >&2; (exit 3)")
    assert (result.code, result.out, result.err) == (3, "a\0b", "c"), vars(result)


def test_channel_cwd(t):
    ready(t)
    t.write({"sub/x": ""})
    real = os.path.realpath(t.ws)
    result = channel(t, "cd sub && pwd", "--cwd-file", f"{t.folder}/cwd").ok()
    assert result.out == f"{real}/sub\n", result.out
    with open(f"{t.folder}/cwd") as f:
        assert f.read() == f"{real}/sub"
    os.remove(f"{t.folder}/cwd")
    result = channel(t, "echo 'a", "--cwd-file", f"{t.folder}/cwd")
    assert result.code != 0 and result.err, vars(result)
    if os.path.exists(f"{t.folder}/cwd"):
        with open(f"{t.folder}/cwd") as f:
            assert f.read() == real
    assert channel(t, "pwd", cwd=f"{t.ws}/sub").ok().out == f"{real}/sub\n"


def test_channel_input(t):
    ready(t)
    text = "".join(f"line {i}\n" for i in range(20000))
    result = channel(t, "cat; echo end", stdin=text).ok()
    assert result.out == f"{text}end\n", len(result.out)


def test_channel_background(t):
    ready(t)
    channel(t, "true").ok()
    result = channel(t, "sleep 30 & echo x").ok()
    assert result.out == "x\n" and result.seconds < 2, vars(result)
    assert "sleep 30" in task_exec(t, t.ws, "ps -o args")


def test_channel_client_killed(t):
    ready(t)
    channel(t, "true").ok()
    for sent in [signal.SIGKILL, signal.SIGTERM, signal.SIGINT]:
        process = channel_start(t, "echo on; sleep 300 & sleep 301")
        assert process.stdout.readline() == "on\n"
        process.send_signal(sent)
        deadline = time.time() + 5
        while "sleep 301" in (found := task_exec(t, t.ws, "ps -o args")):
            assert time.time() < deadline, (sent, found)
            time.sleep(0.1)
        code = process.wait(timeout=5)
        assert sent == signal.SIGKILL or code == 128 + sent, (sent, code)
        if sent != signal.SIGINT:  # Shells let it be ignored in the background.
            time.sleep(0.5)
            assert "sleep 300" not in task_exec(t, t.ws, "ps -o args")


def test_channel_parallel(t):
    ready(t)
    processes = [channel_start(t, f"for i in $(seq 1 2000); do echo {n}; done") for n in range(8)]
    for n, process in enumerate(processes):
        out, err = process.communicate(timeout=60)
        assert process.returncode == 0 and out == f"{n}\n" * 2000, (n, len(out), err)


def test_channel_not_enabled(t):
    repository(t)
    t.image()
    t.cli("task up").ok()
    did_not_run(channel(t, "touch no"), 126)
    did_not_run(channel(t, "touch no", cwd=t.folder), 126)
    assert not os.path.exists(f"{t.ws}/no")


def test_channel_no_daemon(t):
    if not os.getuid():
        raise Skip("root can write everywhere")
    ready(t)
    config = t.env["DCFORGE_CONFIG_DIR"]
    os.makedirs(config, exist_ok=True)
    os.chmod(config, 0o500)
    try:
        did_not_run(channel(t, "touch no"))
    finally:
        os.chmod(config, 0o700)
    assert not os.path.exists(f"{t.ws}/no")
    channel(t, "true").ok()


def test_channel_while_up_runs(t):
    repository(t)
    t.image(postCreateCommand="sleep 5 && touch /created")
    enable(t)
    up = start(t, "task up")
    time.sleep(1.5)
    result = channel(t, "test -f /created && echo yes").ok()
    assert result.out == "yes\n", vars(result)
    up.communicate(timeout=60)


def test_channel_while_up_takes_long(t):
    repository(t)
    t.image(postCreateCommand="sleep 8")
    enable(t)
    up = start(t, "task up")
    time.sleep(1.5)
    result = channel(t, "touch no", env={"DCFORGE_WAIT": "2"})
    did_not_run(result)
    assert "The task environment is still being created. The command did not run. Try again in a minute." in result.err, result.err
    up.communicate(timeout=60)
    assert not os.path.exists(f"{t.ws}/no")


def check_resumes(t, configure, **config):
    ready(t, configure, postStartCommand="echo x >> /starts", **config)
    channel(t, "true").ok()
    t.cli("task pause").ok()
    # It does not read this.
    configure(initializeCommand=f"touch {t.folder}/planted", postStartCommand="touch /other")
    assert channel(t, "cat /starts; ls /other").out == "x\nx\n"
    assert not os.path.exists(f"{t.folder}/planted")


def test_channel_resumes_paused(t):
    check_resumes(t, t.image)


def test_channel_resumes_paused_compose(t):
    health = {"test": "test -f /ready", "interval": "0.2s", "retries": 50}
    database = {"image": t.base, "command": ["sh", "-c", "rm -f /ready; sleep 1; touch /ready; sleep 600"],
                "labels": {"dcforge.test": "1"}, "healthcheck": health}
    app = {"depends_on": {"db": {"condition": "service_healthy"}}}
    check_resumes(t, lambda **config: t.compose(services={"db": database}, app=app, **config))
    states = t.docker("ps", "--filter", f"label={TASK}.workspace={os.path.realpath(t.ws)}", "--format", "{{.Status}}")
    assert "(healthy)" in states or not states, states
    names = [c for c in t.containers() if labels(c).get("com.docker.compose.service") == "db"]
    assert [c["State"]["Health"]["Status"] for c in names] == ["healthy"]


def test_channel_never_creates(t):
    repository(t)
    t.image(initializeCommand=f"touch {t.folder}/planted")
    enable(t)
    result = channel(t, "touch no")
    did_not_run(result)
    assert NO_ENVIRONMENT in result.err, result.err
    assert not os.path.exists(f"{t.folder}/planted") and not os.path.exists(f"{t.ws}/no") and t.containers() == []


def test_channel_marker_only(t):
    """A sandbox can write the mark of a repository that the user didn't integrate."""
    repository(t)
    t.image()
    up = t.cli("task up").ok().json
    t.cli("task pause").ok()
    on_host(t.ws, t, "config", "dcforge.tasks", "true")
    result = channel(t, "touch no")
    did_not_run(result)
    assert "not integrated on this computer" in result.err, result.err
    assert not os.path.exists(f"{t.ws}/no") and not t.inspect(up["containerId"])["State"]["Running"]


def test_channel_marker_removed(t):
    ready(t)
    channel(t, "true").ok()
    on_host(t.ws, t, "config", "--unset", "dcforge.tasks")
    result = channel(t, "touch no")
    did_not_run(result)
    assert "dcforge.tasks is missing" in result.err and not os.path.exists(f"{t.ws}/no"), result.err


def test_channel_docker_settings(t):
    """The daemon uses the Docker of the record, and hears of changes."""
    ready(t)
    channel(t, "true").ok()
    record(t, t.ws, dockerHost="unix:///dcforge-x-none.sock")
    result = channel(t, "touch no")
    did_not_run(result)
    assert "dcforge-x-none.sock" in result.err and not os.path.exists(f"{t.ws}/no"), result.err
    record(t, t.ws)
    channel(t, "true").ok()


def test_channel_tty(t):
    ready(t)
    terminal, inner = pty.openpty()
    fcntl.ioctl(terminal, termios.TIOCSWINSZ, struct.pack("HHHH", 33, 77, 0, 0))
    script = "test -t 0 && stty size; read x; echo got $x; stty size; exit 5"
    process = channel_start(t, script, stdin=inner, stdout=inner, stderr=inner, start_new_session=True,
                            preexec_fn=lambda: fcntl.ioctl(0, termios.TIOCSCTTY, 0))
    os.close(inner)
    output = b""

    def read_until(text):
        nonlocal output
        while text not in output:
            chunk = b""
            if select.select([terminal], [], [], 20)[0]:
                with contextlib.suppress(OSError):
                    chunk = os.read(terminal, 4096)
            output += chunk
            if not chunk:
                process.kill()
                raise AssertionError(output)

    read_until(b"33 77")
    time.sleep(0.5)  # Until Docker watches the size.
    fcntl.ioctl(terminal, termios.TIOCSWINSZ, struct.pack("HHHH", 44, 88, 0, 0))
    time.sleep(1)
    os.write(terminal, b"input\r")
    read_until(b"got input")
    read_until(b"44 88")
    assert process.wait(timeout=10) == 5
    os.close(terminal)


def test_channel_git_identity(t):
    ready(t, image=t.base)
    for file, name in [("one", "Some 'O One"), ("two", "Other")]:
        on_host(t.ws, t, "config", "user.name", name)
        on_host(t.ws, t, "config", "user.email", "one@example.invalid")
        script = f"echo x > {file} && git -c safe.directory='*' add {file} && git -c safe.directory='*' commit -qm {file}"
        channel(t, script).ok()
        shown = t.sh("git", "-C", t.ws, "log", "-1", "--format=%an <%ae> %s", check=True).out
        assert shown == f"{name} <one@example.invalid> {file}\n", shown


def test_channel_log_has_no_commands(t):
    ready(t)
    channel(t, "echo very-secret-word; exit 9")
    with open(f"{t.env['DCFORGE_RUN_DIR']}/daemon.log") as f:
        log = f.read()
    assert " 9\n" in log and "secret" not in log, log


def test_channel_other_worktree(t):
    """A worktree inside of the main checkout does not get the environment of that."""
    main = repository(t)
    inner = os.path.join(main, ".worktrees", "inner")
    on_host(main, t, "worktree", "add", "-q", inner)
    t.workspaces += [main, inner]
    t.ws, tree = main, t.ws
    t.image()
    enable(t)
    t.cli("task up").ok()
    channel(t, "true", cwd=main).ok()
    result = channel(t, "touch no", cwd=inner)
    did_not_run(result)
    assert NO_ENVIRONMENT in result.err, result.err
    t.ws = tree


def test_channel_folder_links(t):
    """A sandboxed agent can write in the folder of the channel, but not make us write elsewhere."""
    ready(t)
    channel(t, "true").ok()
    run = t.env["DCFORGE_RUN_DIR"]
    target = os.path.join(t.folder, "target")
    t.write({target: "mine"})
    request = os.path.join(run, "ab" * 16)
    os.mkdir(request, 0o700)
    os.symlink(target, f"{request}/out")
    os.mkfifo(f"{request}/in", 0o600)
    t.write({f"{request}/request.json": {"version": "0", "cwd": t.ws, "command": "echo bad", "tty": False}})
    keep = os.open(f"{request}/in", os.O_RDWR)
    with open(f"{run}/requests", "w") as f:
        f.write("ab" * 16 + "\n")
    time.sleep(1)
    os.close(keep)
    with open(target) as f:
        assert f.read() == "mine"
    channel(t, "true").ok()
    for name in ["daemon.log", "daemon.lock"]:
        with contextlib.suppress(FileNotFoundError):
            os.remove(f"{run}/{name}")
        os.symlink(target, f"{run}/{name}")
    os.remove(f"{run}/requests")
    time.sleep(1.5)
    channel(t, "true")
    with open(target) as f:
        assert f.read() == "mine"


def test_channel_container_replaced(t):
    ready(t)
    channel(t, "touch /old").ok()
    t.cli("task rm").ok()
    result = channel(t, "touch no")
    did_not_run(result)
    assert NO_ENVIRONMENT in result.err, result.err
    t.cli("task up").ok()
    channel(t, "test ! -e /old").ok()
    t.docker("restart", "-t", "0", t.containers()[0]["Id"])
    channel(t, "test ! -e /old").ok()


def test_channel_protects_git(t):
    """The daemon finds files that Git on the host replaces."""
    main = repository(t)
    t.ws, tree = main, t.ws
    t.image()
    enable(t)
    t.cli("task up").ok()
    channel(t, "true").ok()
    on_host(main, t, "config", "a.b", "c")
    result = channel(t, "echo x >> .git/config")
    assert result.code != 0 and "Read-only" in result.err, vars(result)
    t.ws = tree


def test_channel_overhead(t):
    ready(t)
    channel(t, "true").ok()
    time.sleep(1)

    def median(*command):
        times = []
        for _ in range(30):
            started = time.time()
            subprocess.run(command, cwd=t.ws, env=t.env, check=True, stdin=subprocess.DEVNULL)
            times.append(time.time() - started)
            time.sleep(0.2)
        return statistics.median(times)

    own, host = median(t.options.ours, "bridge", "exec", "--", "true"), median("bash", "-c", "true")
    print(f"channel {own * 1000:.1f} ms, host {host * 1000:.1f} ms")
    assert own - host <= 0.15, (own, host)
