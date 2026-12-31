"""The channel for commands of agents, and how their tools use it."""

import contextlib
import fcntl
import json
import os
import pty
import select
import shlex
import shutil
import signal
import statistics
import struct
import subprocess
import termios
import time

from run import Skip
from task_tests import in_terminal, labels, needs_helper, on_host, start, task_exec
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
    repo = {"tools": ["claude", "codex"], "dockerPath": t.options.docker_path, "dockerHost": None, "dockerContext": None, **settings}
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


def test_channel_forged_session(t):
    """Sandboxes can write to the folder of the channel."""
    repository(t)
    t.image()
    t.cli("task up").ok()
    did_not_run(channel(t, "true"), 126)
    common = os.path.realpath(on_host(t.ws, t, "rev-parse", "--path-format=absolute", "--git-common-dir").strip())
    session = {"root": os.path.realpath(t.ws), "commonDir": common, "tools": ["claude"], "dockerPath": t.options.docker_path}

    def forge(folder):
        t.write({f"{folder}/sessions/1-2-3.json": {"version": 1, "session": session}})
        return open(f"{folder}/sessions/1-2-3.json")

    with forge(t.env["DCFORGE_RUN_DIR"]) as file:
        fcntl.flock(file, fcntl.LOCK_EX)
        did_not_run(channel(t, "touch no"), 126)
    # The same is a session in the other folder, until its process ends.
    with forge(t.env["DCFORGE_CONFIG_DIR"]) as file:
        did_not_run(channel(t, "touch no"), 126)
        fcntl.flock(file, fcntl.LOCK_EX)
        assert channel(t, "uname").ok().out == "Linux\n"
    did_not_run(channel(t, "touch no"), 126)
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
    if t.podman:
        raise Skip("podman does not use DOCKER_HOST")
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
        script = f"echo x > {file} && git add {file} && git commit -qm {file}"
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
    needs_helper(t)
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


CLAUDE_FILE = "claude-1a2b-cwd"


def claude_line(t, command, shell="bash"):
    """What Claude Code gives to its prefix for a command of the model."""
    snapshot = f"{t.folder}/shell-snapshots/snapshot-{shell}-1767-ab12.sh"
    t.write({snapshot: "alias dcf_alias='echo from the snapshot'\n"})
    word = "'" + command.replace("'", "'\"'\"'") + "'"
    return f"source {snapshot} 2>/dev/null || true && eval {word} < /dev/null && pwd -P >| {t.folder}/{CLAUDE_FILE}"


def claude_env(t, **env):
    """With `dcforge` in the path, and the shell of the user."""
    programs = f"{t.folder}/bin"
    os.makedirs(programs, exist_ok=True)
    if not os.path.exists(f"{programs}/dcforge"):
        os.symlink(os.path.realpath(t.options.ours), f"{programs}/dcforge")
    return {"PATH": f"{programs}:{os.environ['PATH']}", "SHELL": "/bin/bash", "CLAUDECODE": "1", "CLAUDE_CODE_SHELL": "", **env}


def claude(t, command, cwd=None, program=None, shell="bash", **env):
    """Runs a command like the Bash tool. The result also has the new folder."""
    file = f"{t.folder}/{CLAUDE_FILE}"
    if os.path.exists(file):
        os.remove(file)
    program = program or [t.options.ours, "bridge", "claude"]
    result = t.sh(*program, claude_line(t, command, shell), cwd=cwd or t.ws, env=claude_env(t, **env))
    result.cwd = None
    if os.path.exists(file):
        with open(file) as f:
            result.cwd = f.read().strip()
    return result


def claude_hook(t, event, cwd=None, session="s-1", **env):
    data = {"session_id": session, "cwd": cwd or t.ws, "hook_event_name": event, "source": "startup"}
    name = {"SessionStart": "session-start", "SessionEnd": "session-end"}[event]
    return t.sh(t.options.ours, "hook", "claude", name, cwd=cwd or t.ws, stdin=json.dumps(data), env=claude_env(t, **env))


def test_bridge_runs_in_container(t):
    ready(t)
    real = os.path.realpath(t.ws)
    t.write({"sub/x": ""})
    result = claude(t, "test -e /.dockerenv -o -e /run/.containerenv && echo 'in it' && cd sub")
    assert (result.code, result.out, result.err, result.cwd) == (0, "in it\n", "", f"{real}/sub"), vars(result)
    result = claude(t, "pwd; echo e >&2; cd ..; sh -c 'exit 7'", cwd=f"{t.ws}/sub")
    # Claude Code gets no folder if a command fails.
    assert (result.code, result.out, result.err, result.cwd) == (7, f"{real}/sub\n", "e\n", None), vars(result)
    line = claude_line(t, "make x").replace("eval ", "")
    did_not_run(t.sh(t.options.ours, "bridge", "claude", line, cwd=t.ws, env=claude_env(t)))
    # Hooks, the status line and MCP servers.
    result = t.sh(t.options.ours, "bridge", "claude", "uname; cat", cwd=t.ws, stdin="x", env=claude_env(t)).ok()
    assert result.out == f"{os.uname().sysname}\nx", result.out


def test_bridge_cd_outside(t):
    ready(t)
    real = os.path.realpath(t.ws)
    result = claude(t, "cd /tmp && pwd")
    assert (result.code, result.out, result.cwd) == (0, "/tmp\n", real), vars(result)
    assert result.err == f"dcforge: The folder stays {real}. /tmp is only in the container.\n", result.err
    assert claude(t, "mkdir /tmp/only && pwd", cwd=result.cwd).ok().out == f"{real}\n"
    assert not os.path.exists("/tmp/only")
    # Also by a command of the host.
    result = claude(t, "cd /tmp && git config --file /dev/null --list").ok()
    assert result.cwd == real and "The folder stays" in result.err, vars(result)


def test_bridge_parts(t):
    ready(t)
    result = claude(t, "touch a && git config x.y marker && test -f a && awk '/marker/' \"$(git rev-parse --git-common-dir)/config\"")
    assert result.code == 0 and "marker" in result.out, vars(result)
    assert on_host(t.ws, t, "config", "x.y").strip() == "marker" and os.path.exists(f"{t.ws}/a")
    result = claude(t, "false; git config x.y other && sh -c 'exit 4'; git config --get x.y")
    assert (result.code, result.out) == (0, "other\n"), vars(result)
    result = claude(t, "mkdir -p sub && cd sub && git config x.y third && ls -d ../sub").ok()
    assert result.cwd == f"{os.path.realpath(t.ws)}/sub" and result.out == "../sub\n", vars(result)
    did_not_run(claude(t, "for i in 1; do git config x.y $i; done; make"))
    assert on_host(t.ws, t, "config", "x.y").strip() == "third"


def test_bridge_parts_stop(t):
    ready(t)
    assert claude(t, "sh -c 'exit 3' && git config x.z z").code == 3
    assert on_host(t.ws, t, "config", "--default", "none", "x.z").strip() == "none"
    result = claude(t, "sh -c 'exit 3' && git config x.z z; make --version >/dev/null 2>&1 || git config x.z y").ok()
    assert on_host(t.ws, t, "config", "x.z").strip() == "y", vars(result)


def test_bridge_host_commands(t):
    """The list is that of the container."""
    ready(t, customizations={"dcforge": {"hostCommands": ["uname -a"]}})
    t.write({".devcontainer/devcontainer.json": {"customizations": {"dcforge": {"hostCommands": ["uname"]}}}})
    host = os.uname().sysname
    assert claude(t, "uname -a").ok().out.startswith(host)
    assert claude(t, "uname -s").ok().out == "Linux\n"
    assert claude(t, "echo $DCFORGE_AGENT; uname -a").ok().out.startswith("1\n"), "agents are marked"


def test_bridge_without_environment(t):
    repository(t)
    t.image()
    enable(t)
    did_not_run(claude(t, "touch no"))
    assert not os.path.exists(f"{t.ws}/no")
    claude(t, "git config x.y z").ok()
    assert claude(t, "dcforge task list").ok().out.startswith("TASK")
    # No daemon is necessary for this.
    assert claude(t, "dcforge task list", DCFORGE_RUN_DIR="/dev/null/x").code == 0


def test_bridge_sandbox(t):
    if not os.getuid():
        raise Skip("root can write everywhere")
    ready(t)
    claude(t, "true").ok()
    run = t.env["DCFORGE_RUN_DIR"]
    os.chmod(run, 0o500)
    try:
        for command in ["touch no", "touch no && git config x.y z"]:
            result = claude(t, command)
            did_not_run(result)
            assert "Claude Code's sandbox" in result.err and "dcforge integrate claude" in result.err, result.err
    finally:
        os.chmod(run, 0o700)
    assert not os.path.exists(f"{t.ws}/no")


def test_bridge_not_enabled(t):
    repository(t)
    commands = ["echo $BASH_VERSION-$ZSH_VERSION; cd /; dcf_alias; exit 3", "cd / && pwd", "echo $0 $- && false", "cat"]
    shells = [s for s in ["bash", "zsh"] if os.path.exists(f"/bin/{s}")]
    for shell in shells:
        for command in commands:
            native = claude(t, command, shell=shell, program=[f"/bin/{shell}", "-c"], SHELL=f"/bin/{shell}")
            result = claude(t, command, shell=shell, SHELL=f"/bin/{shell}")
            keys = ["code", "out", "err", "cwd"]
            assert [vars(result)[k] for k in keys] == [vars(native)[k] for k in keys], (vars(result), vars(native))
    # For another tool only.
    enable(t)
    record(t, t.ws, tools=["codex"])
    assert claude(t, "uname").ok().out == f"{os.uname().sysname}\n"


def script(t, name, program):
    """The script around dcforge as `integrate` writes it."""
    def read(name):
        with open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../assets", name)) as f:
            return f.read()

    text = read(name)
    values = {"@DCFORGE@": shlex.quote(program), "@ENABLED@": shlex.quote(f"{t.env['DCFORGE_CONFIG_DIR']}/enabled"), "@USES_ENVIRONMENT@": read("usesEnvironment.sh")}
    for name, value in values.items():
        assert text.count(name) == 1, name
        text = text.replace(name, value)
    return text


def bridge_script(t, program):
    path = f"{t.folder}/a b/claude-bridge"
    t.write({path: script(t, "claude-bridge.sh", program)})
    os.chmod(path, 0o755)
    return [path]


def test_bridge_script(t):
    ready(t)
    program = bridge_script(t, os.path.realpath(t.options.ours))
    assert claude(t, "uname; exit 4", program=program).out == "Linux\n"
    assert t.sh(*program, "echo \"$0\"; cat", cwd=t.ws, stdin="x").ok().out.endswith("x")


def test_bridge_without_dcforge(t):
    main = repository(t)
    t.image()
    program = bridge_script(t, f"{t.folder}/none/dcforge")

    def works(cwd):
        result = claude(t, "cd / && echo $BASH_VERSION", program=program, cwd=cwd)
        assert (result.code, result.cwd) == (0, "/") and result.out.strip(), vars(result)

    def stops(cwd):
        did_not_run(claude(t, "touch no", program=program, cwd=cwd), 126)
        assert not os.path.exists(f"{cwd}/no")

    works(t.ws)
    enable(t)
    os.makedirs(f"{t.ws}/sub", exist_ok=True)
    for cwd in [t.ws, f"{t.ws}/sub", main]:
        stops(cwd)
    works(t.folder)
    # Hooks, the status line and MCP servers.
    assert t.sh(*program, "echo hook; cat", cwd=t.ws, stdin="x").ok().out == "hook\nx"
    on_host(t.ws, t, "config", "--unset", "dcforge.tasks")
    stops(t.ws)
    os.rename(f"{main}/.git", f"{main}/moved")
    for cwd in [t.ws, main]:
        stops(cwd)
    os.rename(f"{main}/moved", f"{main}/.git")
    os.remove(f"{t.env['DCFORGE_CONFIG_DIR']}/enabled")
    works(t.ws)
    on_host(t.ws, t, "config", "dcforge.tasks", "true")
    stops(t.ws)


def test_bridge_session_start(t):
    repository(t)
    services = {"db": {"image": t.base, "command": "sleep 1000", "ports": ["5432"]}}
    t.compose(services=services, customizations={"dcforge": {"hostCommands": ["gh", "special-tool"]}})
    assert vars(claude_hook(t, "SessionStart").ok())["out"] == ""
    enable(t)
    approve(t)
    result = claude_hook(t, "SessionStart").ok()
    output = result.json["hookSpecificOutput"]
    assert output["hookEventName"] == "SessionStart", result.out
    text = output["additionalContext"]
    for part in [os.path.realpath(t.ws), "Linux", "special-tool", "app, db", "db:5432->127.0.0.1:", "dcforge task ports"]:
        assert part in text, (part, text)
    assert "systemMessage" not in result.json, result.out
    assert claude(t, "uname", CLAUDE_CODE_SESSION_ID="s-1").ok().out == "Linux\n"
    sessions = f"{t.env['DCFORGE_RUN_DIR']}/sessions"
    assert os.listdir(sessions) == ["claude-s-1.json"]
    # A session in the environment never gets to the host by leaving the repository.
    result = claude(t, "touch no", cwd=t.folder, CLAUDE_CODE_SESSION_ID="s-1")
    did_not_run(result)
    assert "outside" in result.err and not os.path.exists(f"{t.folder}/no")
    claude(t, "true", cwd=t.folder, CLAUDE_CODE_SESSION_ID="s-2").ok()
    claude_hook(t, "SessionEnd").ok()
    assert os.listdir(sessions) == []


def approve(t):
    """The user runs it at a terminal, and removes what it creates."""
    in_terminal(t, "task up").ok()
    t.cli("task rm").ok()


def test_bridge_session_errors(t):
    repository(t)
    enable(t)
    on_host(t.ws, t, "config", "--unset", "dcforge.tasks")
    result = claude_hook(t, "SessionStart").ok()
    assert "dcforge integrate" in result.json["systemMessage"], result.out
    on_host(t.ws, t, "config", "dcforge.tasks", "true")
    result = claude_hook(t, "SessionStart").ok()  # There is no configuration.
    assert "not found" in result.json["systemMessage"], result.out
    assert "did not start" in result.json["hookSpecificOutput"]["additionalContext"], result.out


def test_bridge_session_slow(t):
    """The environment is still being created when the session starts."""
    repository(t)
    t.image(postCreateCommand="test -e quick || sleep 13; touch created")
    enable(t)
    t.write({"quick": ""})
    approve(t)
    for name in ["quick", "created"]:
        os.remove(f"{t.ws}/{name}")
    result = claude_hook(t, "SessionStart").ok()
    assert result.seconds < 13 and "still being created" in result.json["hookSpecificOutput"]["additionalContext"], vars(result)
    # It waits for the environment.
    claude(t, "test -e created").ok()


def test_bridge_session_unapproved(t):
    ready(t)
    t.cli("task rm").ok()
    for number, command in enumerate(["touch first", "touch second"]):
        t.image(initializeCommand=command)
        result = claude_hook(t, "SessionStart").ok()
        for text in [result.json["systemMessage"], result.json["hookSpecificOutput"]["additionalContext"]]:
            assert "'dcforge task up' in a terminal" in text, result.out
        assert not os.path.exists(f"{t.ws}/{command.split()[1]}")
        assert ("changed since" in result.json["systemMessage"]) == (number > 0), result.out
        if number == 0:
            in_terminal(t, "task up").ok()
            assert os.path.exists(f"{t.ws}/first")


def test_bridge_dcforge(t):
    """Agents can't affect other tasks."""
    main = ready(t)
    other = f"{t.folder}/second/{os.path.basename(t.ws)}"
    t.workspaces.append(other)
    on_host(main, t, "worktree", "add", other)
    t.write({".devcontainer/devcontainer.json": {"image": t.base, "mounts": ["source=v,target=/v,type=volume"], "runArgs": ["--label", "dcforge.test=1"]}}, other)
    second = t.cli("task up", ws=other).ok().json

    def everything():
        found = [(c["Id"], c["State"]["Status"], c["State"]["StartedAt"]) for c in t.containers()]
        return sorted(found), t.docker("volume", "ls", "-q", "--filter", f"label={TASK}={second['taskId']}")

    before = everything()
    assert len(before[0]) == 2 and before[1], before
    rm = f"dcforge task rm --task {second['taskId']}"
    commands = [rm, "dcforge task gc --stopped-days 0", "dcforge task pause", "dcforge integrate claude --remove"]
    for command in commands + [f"cd sub; {rm}", f"DCFORGE_AGENT= {rm}", f"time {rm}", f"git config --get x; {rm}"]:
        did_not_run(claude(t, command))
    assert everything() == before
    assert second["taskId"] in claude(t, "dcforge task list").ok().out


def test_bridge_task_up_unapproved(t):
    ready(t)
    t.cli("task rm").ok()
    t.image(initializeCommand="touch planted")
    for _ in range(2):
        result = claude(t, "dcforge task up")
        assert result.code == 1 and "in a terminal" in result.out + result.err, vars(result)
    assert not os.path.exists(f"{t.ws}/planted")
    result = claude_hook(t, "SessionStart").ok()
    assert "in a terminal" in result.json["systemMessage"] and not os.path.exists(f"{t.ws}/planted")


def codex_hook(t, command, cwd=None, event="PreToolUse", program=None, workdir=None, **env):
    """Runs the hook for a command of the model. `program` is the dcforge in its script."""
    cwd = cwd or t.ws
    text = script(t, "codex-hook.sh", program or os.path.realpath(t.options.ours))
    data = {"session_id": "c-1", "cwd": cwd, "hook_event_name": event}
    data.update({"source": "startup"} if event == "SessionStart" else {"tool_name": "Bash", "tool_input": {"command": command, **({"workdir": workdir} if workdir else {})}})
    env = {"CODEX_HOME": f"{t.folder}/codex", "SHELL": "/bin/bash", **env}
    return t.sh("/bin/sh", "-c", text, cwd=cwd, stdin=json.dumps(data), env=env)


def codex(t, command, cwd=None, **env):
    """Runs a command like Codex with the hook. None if it was denied."""
    result = codex_hook(t, command, cwd, **env).ok()
    if result.out:
        output = result.json["hookSpecificOutput"]
        assert output["hookEventName"] == "PreToolUse", output
        if output["permissionDecision"] == "deny":
            return None, output["permissionDecisionReason"]
        assert output["permissionDecision"] == "allow", output
        command = output["updatedInput"]["command"]
    return t.sh("/bin/bash", "-c", command, cwd=cwd or t.ws, env={"SHELL": "/bin/bash", **env}), command


def test_codex_hook_round_trip(t):
    ready(t)
    result, command = codex(t, "uname; echo 'a  \"b\"' && cd / && exit 6")
    assert (result.code, result.out) == (6, "Linux\na  \"b\"\n"), vars(result)
    assert codex(t, command)[0].out == result.out, "changed once"
    result, _ = codex(t, "git config x.y z")
    assert result.code == 0 and on_host(t.ws, t, "config", "x.y").strip() == "z"
    result, reason = codex(t, "make; git config x.y other")
    assert result is None and "2. On the user's computer: git config x.y other" in reason, reason
    result, reason = codex(t, "dcforge task rm")
    assert result is None and "The command did not run." in reason, reason
    # What the hook would not have changed.
    did_not_run(t.sh(t.options.ours, "bridge", "codex", "git config x.y other", cwd=t.ws))
    # In other repositories nothing changes.
    result, command = codex(t, "uname", cwd=t.folder)
    assert command == "uname", command
    did_not_run(t.sh(t.options.ours, "bridge", "codex", "touch no", cwd=t.folder))
    # The model can choose the folder.
    data = {"cwd": t.folder, "hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "make", "workdir": t.ws}}
    changed = t.sh(t.options.ours, "hook", "codex", stdin=json.dumps(data)).json["hookSpecificOutput"]["updatedInput"]
    assert "bridge codex" in changed["command"] and changed["workdir"] == t.ws, changed
    patch = {**data, "cwd": t.ws, "tool_name": "apply_patch"}
    assert t.sh(t.options.ours, "hook", "codex", stdin=json.dumps(patch)).ok().out == ""


def test_codex_workdir(t):
    """A folder that the model names is not a way to this computer."""
    ready(t)
    os.makedirs(f"{t.ws}/sub")
    for workdir in ["sub", f"{t.ws}/sub"]:
        hook = codex_hook(t, "pwd", workdir=workdir).ok().json["hookSpecificOutput"]
        assert hook["permissionDecision"] == "allow", hook
    for workdir in ["/tmp", "..", "/"]:
        hook = codex_hook(t, "touch no", workdir=workdir).ok().json["hookSpecificOutput"]
        reason = hook.get("permissionDecisionReason", "")
        assert hook["permissionDecision"] == "deny" and os.path.realpath(t.ws) in reason and "did not run" in reason, hook
    did_not_run(t.sh(t.options.ours, "bridge", "codex", "touch no", cwd=t.folder))
    assert not os.path.exists(f"{t.folder}/no")
    # Another repository that the user works in.
    other = f"{t.folder}/other"
    os.makedirs(other)
    on_host(other, t, "init", "-q")
    assert codex_hook(t, "ls", workdir=other).ok().out == ""


def test_codex_hook_hangs(t):
    """Codex runs the command on this computer if a hook takes longer than its time limit."""
    ready(t)
    t.stop_daemon()
    t.write({f"{t.folder}/bin/hangs": "#!/bin/sh\nexec sleep 100\n"})
    os.chmod(f"{t.folder}/bin/hangs", 0o755)
    record(t, t.ws, dockerPath=f"{t.folder}/bin/hangs")
    result = codex_hook(t, "touch no", DCFORGE_WAIT="2")
    hook = result.ok().json["hookSpecificOutput"]
    assert result.seconds < 30 and hook["permissionDecision"] == "deny", vars(result)
    assert "did not run" in hook["permissionDecisionReason"], hook
    with contextlib.suppress(subprocess.CalledProcessError):
        subprocess.run(["pkill", "-f", f"{t.folder}/bin/hangs"], check=True)


def test_bridge_enters_repository(t):
    """From a folder that is not in it, where all commands run on this computer."""
    ready(t)
    name = os.path.basename(t.ws)
    env = {"HOME": t.folder}
    for command in [f"cd {name} && touch no", f"cd ./{name}; touch no", f"cd / && cd '{t.ws}' && touch no", f"(cd {name} && touch no)", f"cd ~/{name} && touch no"]:
        result = claude(t, command, cwd=t.folder, **env)
        did_not_run(result)
        assert "as a separate command first" in result.err, result.err
        hook = codex_hook(t, command, cwd=t.folder, **env).ok().json["hookSpecificOutput"]
        assert hook["permissionDecision"] == "deny" and "workdir" in hook["permissionDecisionReason"], hook
    assert not os.path.exists(f"{t.ws}/no") and not os.path.exists(f"{t.folder}/no")
    for command, folder in [(f"cd {name}", t.ws), (f"echo cd {name}", t.folder), ("cd bin && true", f"{t.folder}/bin")]:
        assert claude(t, command, cwd=t.folder, **env).ok().cwd == os.path.realpath(folder), command
        assert codex_hook(t, command, cwd=t.folder, **env).ok().out == "", command


def test_codex_hook_session(t):
    ready(t)
    result = codex_hook(t, None, event="SessionStart").ok()
    assert "Linux" in result.json["hookSpecificOutput"]["additionalContext"], result.out
    assert os.listdir(f"{t.env['DCFORGE_RUN_DIR']}/sessions") == ["codex-c-1.json"]
    t.image(initializeCommand="touch planted")
    result = codex_hook(t, None, event="SessionStart").ok()
    assert "in a terminal" in result.json["systemMessage"], result.out
    result, reason = codex(t, "dcforge task up")
    assert result is None and "in a terminal" in reason, reason
    assert not os.path.exists(f"{t.ws}/planted")


def test_codex_hook_without_dcforge(t):
    repository(t)
    t.image()
    missing = f"{t.folder}/none/dcforge"
    assert codex_hook(t, "ls", program=missing).ok().out == ""
    enable(t)
    did_not_run(codex_hook(t, "ls", program=missing), 2)
    on_host(t.ws, t, "config", "--unset", "dcforge.tasks")
    did_not_run(codex_hook(t, "ls", program=missing), 2)
    result, reason = codex(t, "ls")
    assert result is None and "dcforge integrate" in reason, reason
    codex_hook(t, "ls", program=missing, cwd=t.folder).ok()


def test_codex_hook_crash(t):
    repository(t)
    t.image()
    crash = f"{t.folder}/crash"
    t.write({crash: "#!/bin/sh\nexit 101\n"})
    os.chmod(crash, 0o755)
    codex_hook(t, "ls", program=crash).ok()
    enable(t)
    did_not_run(codex_hook(t, "ls", program=crash), 2)
    result = t.sh(t.options.ours, "hook", "codex", stdin="{", cwd=t.ws)
    assert result.code == 1 and result.err, vars(result)


def test_codex_sandbox(t):
    if not os.getuid():
        raise Skip("root can write everywhere")
    ready(t)
    _, command = codex(t, "touch no")
    os.chmod(t.env["DCFORGE_RUN_DIR"], 0o500)
    try:
        result = t.sh("/bin/sh", "-c", command, cwd=t.ws)
        did_not_run(result)
        assert "Codex's read-only sandbox" in result.err, result.err
    finally:
        os.chmod(t.env["DCFORGE_RUN_DIR"], 0o700)


def test_codex_real_rules(t):
    if not shutil.which("codex"):
        raise Skip("needs codex")
    ready(t)
    rules = 'prefix_rule(pattern=["touch"], decision="forbidden", justification="no touching")\nprefix_rule(pattern=["make"], decision="prompt")\n'
    t.write({f"{t.folder}/codex/rules/default.rules": rules, ".codex/rules/more.rules": 'prefix_rule(pattern=["rm"], decision="forbidden")\n'})
    for command, expected in [("ls && touch x", "no touching"), ("make", "approval"), ("rm x", "forbid")]:
        result, reason = codex(t, command)
        assert result is None and expected in reason, reason
    assert codex(t, "uname")[0].out == "Linux\n"
    t.write({".codex/rules/more.rules": "prompt("})
    result, reason = codex(t, "uname")
    assert result is None and "can't be checked" in reason, reason


def test_codex_sandbox_channel(t):
    """In the real sandbox of Codex, which needs no login."""
    if not shutil.which("codex"):
        raise Skip("needs codex")
    ready(t)
    home, run = f"{t.folder}/codex", t.env["DCFORGE_RUN_DIR"]
    config = f'[sandbox_workspace_write]\nwritable_roots = [{json.dumps(run)}]\n'

    def sandbox(*command, **kwargs):
        return t.sh("codex", "sandbox", "-c", 'sandbox_mode="workspace-write"', "--", *command, cwd=t.ws, **kwargs)  # It is read-only without the option.

    t.write({f"{home}/config.toml": config})
    result = sandbox("touch", "inside")
    if result.code:
        raise Skip(f"the sandbox of codex does not work here: {result.err.strip()[-300:]}")
    assert sandbox("touch", f"{t.folder}/outside").code != 0 and not os.path.exists(f"{t.folder}/outside")
    command = codex(t, "uname; cat; exit 3")[1]
    result = sandbox("/bin/sh", "-c", command, stdin="input")
    assert result.code == 3 and result.out == "Linux\ninput", vars(result)
    t.write({f"{home}/config.toml": '[sandbox_workspace_write]\nexclude_slash_tmp = true\n'})
    result = sandbox("/bin/sh", "-c", codex(t, "uname")[1])
    did_not_run(result)
    assert "sandbox" in result.err and not result.out, vars(result)
