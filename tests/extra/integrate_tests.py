"""`integrate`: what it changes in the settings of tools, and that the tools work with it."""

import json
import os
import shlex
import shutil
import sys

from bridge_tests import claude_env, claude_line, did_not_run
from task_tests import in_terminal, on_host
from worktree_tests import repository

PREFIX = "CLAUDE_CODE_SHELL_PREFIX"


def integrate(t, tool, *args, ws=None, **env):
    return t.sh(t.options.ours, "integrate", tool, *args, "--workspace-folder", ws or t.ws, env=env)


def files(*folders):
    """The content of all files."""
    found = {}
    for folder in folders:
        for path, _, names in os.walk(folder):
            for name in names:
                with open(os.path.join(path, name), "rb") as f:
                    found[os.path.join(path, name)] = f.read()
    return found


def with_changes(value, changes):
    """What the changes of the output do to the settings."""
    value = json.loads(json.dumps(value))
    for change in changes:
        *names, last = change["setting"].removesuffix("[]").split(".")
        target = value
        for name in names:
            target = target.setdefault(name, {})
        if change["setting"].endswith("[]"):
            target.setdefault(last, []).append(change["value"])
        else:
            target[last] = change["value"]
    return value


def user_settings(t, text):
    path = f"{t.env['CLAUDE_CONFIG_DIR']}/settings.json"
    t.write({path: text})
    return path


def run_claude(t, command, cwd=None):
    """Runs a command as Claude Code does with the settings of the user."""
    with open(f"{t.env['CLAUDE_CONFIG_DIR']}/settings.json") as f:
        prefix = json.load(f).get("env", {}).get(PREFIX)
    line = claude_line(t, command)
    line = f"{shlex.quote(prefix)} {shlex.quote(line)}" if prefix else line
    return t.sh("/bin/bash", "-c", line, cwd=cwd or t.ws, env=claude_env(t))


def test_integrate_reports_exactly(t):
    repository(t)
    t.image()
    text = '{\n    "model": "x",\n    "sandbox": {"enabled": true},\n    "hooks": {"SessionStart": [{"hooks": []}]}\n}'
    path = user_settings(t, text)
    git = f"{on_host(t.ws, t, 'rev-parse', '--path-format=absolute', '--git-common-dir').strip()}/config"
    git = os.path.realpath(git)
    folders = [t.env["CLAUDE_CONFIG_DIR"], t.ws, os.path.dirname(git)]
    before = files(*folders)
    dry = integrate(t, "claude", "--dry-run").ok()
    assert files(*folders) == before and dry.json["dryRun"] is True, dry.out
    result = integrate(t, "claude").ok()
    assert result.json["changes"] == dry.json["changes"] and result.json["outcome"] == "success", (result.out, dry.out)
    assert result.json["tool"] == "claude" and result.json["dryRun"] is False, result.out
    after = files(*folders)
    assert {p for p in {**before, **after} if before.get(p) != after.get(p)} == {path, git}, after.keys()
    changes = result.json["changes"]
    assert {c["file"] for c in changes} == {path, git} and {c["action"] for c in changes} == {"add"}, changes
    own = [c for c in changes if c["file"] == path]
    assert with_changes(json.loads(text), own) == json.loads(after[path])
    assert [(c["setting"], c["value"]) for c in changes if c["file"] == git] == [("dcforge.tasks", "true")], changes
    assert on_host(t.ws, t, "config", "dcforge.tasks").strip() == "true"
    loose = [c for c in changes if c["loosensSandbox"]]
    assert [(c["setting"], c["value"]) for c in loose] == [("sandbox.filesystem.allowWrite[]", t.env["DCFORGE_RUN_DIR"])], loose
    for part in [path, git, PREFIX, t.env["DCFORGE_RUN_DIR"], "sandbox"]:
        assert part in result.err, (part, result.err)
    assert any("dcforge task up" in step for step in result.json["nextSteps"]), result.out
    again = integrate(t, "claude").ok()
    assert again.json["changes"] == [] and files(*folders) == after, again.out
    dry = integrate(t, "claude", "--remove", "--dry-run").ok().json["changes"]
    assert files(*folders) == after
    removed = integrate(t, "claude", "--remove").ok().json["changes"]
    key = lambda c: (c["file"], c["setting"], json.dumps(c["value"]))
    assert removed == dry and sorted(map(key, removed)) == sorted(map(key, changes)), removed
    assert {c["action"] for c in removed} == {"remove"}
    assert files(*folders)[path] == before[path]
    assert "tasks" not in files(*folders)[git].decode()
    assert integrate(t, "claude", "--remove").ok().json["changes"] == []


def test_integrate_claude_works(t):
    repository(t)
    t.image()
    user_settings(t, "{}")
    integrate(t, "claude", "--docker-path", t.options.docker_path).ok()
    did_not_run(run_claude(t, "touch no"))
    in_terminal(t, "task up").ok()
    assert run_claude(t, "uname").ok().out == "Linux\n"
    with open(f"{t.env['CLAUDE_CONFIG_DIR']}/settings.json") as f:
        hooks = json.load(f)["hooks"]
    data = json.dumps({"session_id": "s", "cwd": t.ws, "hook_event_name": "SessionStart"})
    command = hooks["SessionStart"][0]["hooks"][0]["command"]
    result = t.sh("/bin/sh", "-c", command, cwd=t.ws, stdin=data).ok()
    assert "Linux" in result.json["hookSpecificOutput"]["additionalContext"], result.out
    command = hooks["SessionEnd"][0]["hooks"][0]["command"]
    assert t.sh("/bin/sh", "-c", command, cwd=t.ws, stdin=data).ok().out == ""
    # An agent can't undo it.
    result = integrate(t, "claude", "--remove", DCFORGE_AGENT="1")
    assert result.code == 1 and "terminal" in result.err, vars(result)
    assert run_claude(t, "uname").ok().out == "Linux\n"


def test_integrate_two_repositories(t):
    repository(t)
    t.image()
    path = user_settings(t, '{"a": [1,2]}')
    first, second = t.ws, f"{t.folder}/second/{os.path.basename(t.ws)}"
    os.makedirs(second)
    on_host(second, t, "init", "-q")
    t.write({".devcontainer/devcontainer.json": {"image": t.base, "runArgs": ["--label", "dcforge.test=1"]}}, second)
    t.workspaces.append(second)
    for ws in [first, second]:
        integrate(t, "claude", "--docker-path", t.options.docker_path, ws=ws).ok()
        t.cli("task up", ws=ws).ok()
        assert run_claude(t, "uname", cwd=ws).ok().out == "Linux\n"
    result = integrate(t, "claude", "--remove", ws=first).ok()
    assert [c["setting"] for c in result.json["changes"]] == ["dcforge.tasks"] and "other repositories" in result.err, vars(result)
    host = os.uname().sysname
    assert run_claude(t, "uname", cwd=first).ok().out == f"{host}\n"
    assert run_claude(t, "uname", cwd=second).ok().out == "Linux\n"
    integrate(t, "claude", "--remove", ws=second).ok()
    with open(path) as f:
        assert f.read() == '{"a": [1,2]}'
    assert os.listdir(t.env["CLAUDE_CONFIG_DIR"]) == ["settings.json"]


def test_integrate_new_worktree(t):
    main = repository(t)
    t.image()
    integrate(t, "claude", "--docker-path", t.options.docker_path, ws=main).ok()
    new = f"{t.folder}/new/{os.path.basename(t.ws)}"
    t.workspaces.append(new)
    on_host(main, t, "worktree", "add", new)
    t.write({".devcontainer/devcontainer.json": {"image": t.base, "runArgs": ["--label", "dcforge.test=1"]}}, new)
    t.cli("task up", ws=new).ok()
    t.cli("task up").ok()
    assert run_claude(t, "touch only-new && hostname", cwd=new).ok().out != run_claude(t, "hostname").ok().out
    assert os.path.exists(f"{new}/only-new") and not os.path.exists(f"{t.ws}/only-new")


def test_integrate_errors(t):
    os.makedirs(t.ws, exist_ok=True)
    result = integrate(t, "claude")
    assert result.code == 1 and result.json["outcome"] == "error" and "Git repository" in result.err, vars(result)
    repository(t)
    for text in ['{"env": {"CLAUDE_CODE_SHELL_PREFIX": "/other"}}', "{"]:
        path = user_settings(t, text)
        result = integrate(t, "claude")
        assert result.code == 1 and "Nothing was changed" in result.err, vars(result)
        with open(path) as f:
            assert f.read() == text
        assert on_host(t.ws, t, "config", "--default", "none", "dcforge.tasks").strip() == "none"
    assert integrate(t, "vim").code == 1


def codex_hooks(folder):
    with open(f"{folder}/hooks.json") as f:
        return json.load(f)["hooks"]


def run_hook(t, hooks, event, cwd=None, command="uname", **env):
    """Runs our hook, which is the last one."""
    data = {"session_id": "s", "cwd": cwd or t.ws, "hook_event_name": event, "tool_name": "Bash", "tool_input": {"command": command}}
    return t.sh("/bin/sh", "-c", hooks[event][-1]["hooks"][-1]["command"], cwd=cwd or t.ws, stdin=json.dumps(data), env=env)


def fake_codex(t, state="trusted"):
    """A `codex` in the path that says that the hooks have this state."""
    script = f"""#!/usr/bin/env python3
import json, os, sys
for line in sys.stdin:
    d = json.loads(line)
    if d.get("method") == "hooks/list":
        with open(os.environ["CODEX_HOME"] + "/hooks.json") as f:
            groups = json.load(f)["hooks"].values()
        hooks = [{{"command": h["command"], "trustStatus": "{state}"}} for g in groups for e in g for h in e["hooks"]]
        print(json.dumps({{"id": d["id"], "result": {{"data": [{{"hooks": hooks}}]}}}}), flush=True)
    elif "id" in d:
        print(json.dumps({{"id": d["id"], "result": {{}}}}), flush=True)
"""
    t.write({f"{t.folder}/fake/codex": script})
    os.chmod(f"{t.folder}/fake/codex", 0o755)
    return {"PATH": f"{t.folder}/fake:{os.environ['PATH']}"}


def test_integrate_codex(t):
    repository(t)
    t.image()
    home = t.env["CODEX_HOME"]
    text = '{"hooks": {"PreToolUse": [{"matcher": "x", "hooks": []}]}}'
    t.write({f"{home}/hooks.json": text})
    result = integrate(t, "codex", "--docker-path", t.options.docker_path, **fake_codex(t, "untrusted")).ok()
    assert result.json["nextSteps"][0].startswith("Start codex and trust the two hooks"), result.out
    result = integrate(t, "codex", "--docker-path", t.options.docker_path, **fake_codex(t)).ok()
    assert result.json["changes"] == [] and not any("/hooks" in s for s in result.json["nextSteps"]), result.out
    t.cli("task up").ok()
    hooks = codex_hooks(home)
    changed = run_hook(t, hooks, "PreToolUse").ok().json["hookSpecificOutput"]["updatedInput"]["command"]
    assert t.sh("/bin/bash", "-c", changed, cwd=t.ws).ok().out == "Linux\n"
    assert "Linux" in run_hook(t, hooks, "SessionStart").ok().json["hookSpecificOutput"]["additionalContext"]
    assert run_hook(t, hooks, "PreToolUse", cwd=t.folder).ok().out == ""


def test_integrate_codex_remove(t):
    repository(t)
    home = t.env["CODEX_HOME"]
    text = '{ "hooks": {"PreToolUse": [{"matcher": "x", "hooks": []}]}}'
    t.write({f"{home}/hooks.json": text})
    env = fake_codex(t)
    integrate(t, "codex", **env).ok()
    integrate(t, "claude", **env).ok()
    removed = integrate(t, "codex", "--remove", **env).ok().json["changes"]
    assert {c["setting"] for c in removed} == {"hooks.SessionStart[]", "hooks.PreToolUse[]"}, removed
    with open(f"{home}/hooks.json") as f:
        assert f.read() == text
    assert on_host(t.ws, t, "config", "dcforge.tasks").strip() == "true", "Claude Code still uses it"
    integrate(t, "codex", **env).ok()
    with open(f"{home}/hooks.json") as f:
        hooks = json.load(f)
    hooks["hooks"]["PreToolUse"].append({"matcher": "later", "hooks": []})
    t.write({f"{home}/hooks.json": hooks})
    result = integrate(t, "codex", "--remove", **env).ok()
    assert [h["matcher"] for h in codex_hooks(home)["PreToolUse"]] == ["x", "later"]
    assert any("trust" in s for s in result.json["nextSteps"]), result.out


def test_integrate_orca(t):
    repository(t)
    result = integrate(t, "orca").ok()
    assert result.json["changes"] == []
    assert [s for s in result.json["nextSteps"] if "integrate claude" in s] and [s for s in result.json["nextSteps"] if "integrate codex" in s]
    integrate(t, "claude").ok()
    steps = integrate(t, "orca").ok().json["nextSteps"]
    assert not any("integrate claude" in s for s in steps) and any("integrate codex" in s for s in steps), steps


def without_dcforge(t):
    """A path with only Git, from the computer of somebody else."""
    tools = f"{t.folder}/tools"
    os.makedirs(tools, exist_ok=True)
    for name in ["git", "sh", "cat"]:
        if not os.path.exists(f"{tools}/{name}"):
            os.symlink(shutil.which(name), f"{tools}/{name}")
    return {"PATH": tools, "DCFORGE_CONFIG_DIR": f"{t.folder}/other", "HOME": f"{t.folder}/other"}


def shared_scripts(t):
    with open(f"{t.ws}/orca.yaml") as f:
        orca = f.read()
    with open(f"{t.ws}/.codex/environments/environment.toml") as f:
        toml = f.read()
    setup, archive = orca.split("  archive: |\n")
    lines = lambda text: "\n".join(line.strip() for line in text.splitlines())
    parts = toml.split("'''")
    return [lines(setup.split("  setup: |\n")[1]), lines(archive), parts[1], parts[3]]


def test_integrate_shared_without_dcforge(t):
    repository(t)
    for tool in ["claude", "codex", "orca"]:
        integrate(t, tool, "--shared", **fake_codex(t)).ok()
    changed = on_host(t.ws, t, "status", "--porcelain", "-uall").split()
    for file in [".claude/settings.json", ".codex/hooks.json", ".codex/environments/environment.toml", "orca.yaml"]:
        assert file in changed, changed
    with open(f"{t.ws}/.claude/settings.json") as f:
        claude = json.load(f)["hooks"]
    codex = codex_hooks(f"{t.ws}/.codex")
    on_host(t.ws, t, "config", "--unset", "dcforge.tasks")  # Somebody else has only the files.
    env = without_dcforge(t)
    for hooks, event in [(claude, "SessionStart"), (codex, "SessionStart"), (codex, "PreToolUse")]:
        result = run_hook(t, hooks, event, **env)
        assert result.code == 0 and "dcforge is not installed" in result.out + result.err, (event, vars(result))
    for script in shared_scripts(t):
        result = t.sh("/bin/sh", "-c", script, cwd=t.ws, env=env)
        assert result.code == 0 and "dcforge is not installed" in result.out + result.err, (script, vars(result))
    # With dcforge, but not integrated.
    env = {**claude_env(t), "DCFORGE_CONFIG_DIR": f"{t.folder}/other", "CLAUDE_CONFIG_DIR": f"{t.folder}/other", "CODEX_HOME": f"{t.folder}/other"}
    for hooks, tool in [(claude, "claude"), (codex, "codex")]:
        result = run_hook(t, hooks, "SessionStart", **env).ok()
        assert f"dcforge integrate {tool}" in result.json["systemMessage"], vars(result)
    assert run_hook(t, codex, "PreToolUse", **env).ok().out == ""


def test_integrate_shared(t):
    repository(t)
    t.image()
    fake = fake_codex(t)
    for tool in ["claude", "codex"]:
        integrate(t, tool, "--shared", "--docker-path", t.options.docker_path, **fake).ok()
    t.cli("task up").ok()
    env = claude_env(t)
    codex = codex_hooks(f"{t.ws}/.codex")
    with open(f"{t.ws}/.claude/settings.json") as f:
        claude = json.load(f)["hooks"]
    # The hooks of the user do this already.
    for hooks in [claude, codex]:
        assert run_hook(t, hooks, "SessionStart", **env).ok().out == ""
    changed = run_hook(t, codex, "PreToolUse", **env).ok().json["hookSpecificOutput"]["updatedInput"]["command"]
    assert t.sh("/bin/bash", "-c", changed, cwd=t.ws, env=env).ok().out == "Linux\n"
    # An enabled repository never falls back to the host.
    did_not_run(run_hook(t, codex, "PreToolUse", **{**without_dcforge(t), "DCFORGE_CONFIG_DIR": t.env["DCFORGE_CONFIG_DIR"]}), 2)
    for tool in ["claude", "codex"]:
        integrate(t, tool, "--shared", "--remove", **fake).ok()
    assert "claude" not in on_host(t.ws, t, "status", "--porcelain", "-uall") + str(os.listdir(t.env["CLAUDE_CONFIG_DIR"]))
    assert not os.path.exists(f"{t.ws}/.codex/hooks.json")


def doctor(t, **env):
    """The checks by name, after comparing both kinds of output."""
    env = {"GIT_CONFIG_GLOBAL": "/dev/null", **env}  # Whether the user signs commits.
    result = t.sh(t.options.ours, "doctor", "--json", "--workspace-folder", t.ws, "--docker-path", env.pop("docker", t.options.docker_path), env=env)
    checks = {c["check"]: c for c in result.json["checks"]}
    assert result.code == int(any(c["status"] == "error" for c in checks.values())), vars(result)
    for check in checks.values():
        assert (check["status"] in ["warning", "error"]) == bool(check["fix"]), check
    return checks


def allow_channel(t):
    """What the user adds to the settings of Codex."""
    roots = json.dumps([t.env["DCFORGE_RUN_DIR"]])
    t.write({f"{t.env['CODEX_HOME']}/config.toml": f"[sandbox_workspace_write]\nwritable_roots = {roots}\nnetwork_access = true\n"})


def test_doctor_everything_fine(t):
    repository(t)
    t.image()
    user_settings(t, "{}")
    env = fake_codex(t)
    allow_channel(t)
    checks = doctor(t, **env)
    assert {n: c["status"] for n, c in checks.items() if n not in ["docker", "compose", "workspace-shared", "helper-image"]} == {
        "enabled": "skipped", "approved": "warning", "claude": "skipped", "codex": "skipped", "sandbox": "skipped", "channel": "skipped", "git": "ok"}, checks
    for tool in ["claude", "codex"]:
        integrate(t, tool, "--docker-path", t.options.docker_path, **env).ok()
    assert "has not been created" in doctor(t, **env)["channel"]["message"]
    in_terminal(t, "task up").ok()
    checks = doctor(t, **env)
    bad = [c for c in checks.values() if c["status"] not in ["ok", "skipped"] and c["check"] != "compose"]
    assert not bad and checks["channel"]["status"] == "ok" and " ms" in checks["channel"]["message"], checks
    result = t.sh(t.options.ours, "doctor", cwd=t.ws, env=env)
    assert "channel" in result.out and "{" not in result.out, result.out
    # It does not start anything.
    t.cli("task pause").ok()
    assert doctor(t, **env)["channel"]["status"] == "skipped"
    assert t.inspect(t.containers()[0]["Id"])["State"]["Status"] == "exited"


def test_doctor_docker(t):
    repository(t)
    t.image()
    checks = doctor(t, docker="/nowhere/docker")
    assert checks["docker"]["status"] == "error" and checks["channel"]["status"] == "skipped", checks
    # Old, or without Docker Compose, which only matters for configurations that use it.
    script = """#!/bin/sh
case "$*" in
*compose*) [ -z "$COMPOSE" ] && exit 1; echo "$COMPOSE" ;;
version*) echo 27.0.0 ;;
"image inspect"*) exit 1 ;;
"context inspect"*) echo "colima unix:///nowhere/.colima/default/docker.sock" ;;
esac
"""
    t.write({f"{t.folder}/bin/docker": script})
    os.chmod(f"{t.folder}/bin/docker", 0o755)
    env = {"docker": f"{t.folder}/bin/docker", "PATH": f"{t.folder}/bin:/usr/bin:/bin"}
    checks = doctor(t, **env)
    assert [checks[n]["status"] for n in ["docker", "compose", "helper-image"]] == ["ok", "warning", "warning"], checks
    t.compose()
    for version, status in [("2.24.3", "error"), ("", "error"), ("2.24.4", "ok")]:
        assert doctor(t, COMPOSE=version, **env)["compose"]["status"] == status, version
    if sys.platform == "darwin":
        t.write({f"{t.folder}/vm/.colima/default/colima.yaml": "mounts:\n  - location: /elsewhere\n"})
        t.write({f"{t.folder}/bin/docker": script.replace("/nowhere", f"{t.folder}/vm")})
        checks = doctor(t, DOCKER_HOST=f"unix://{t.folder}/vm/.colima/default/docker.sock", **env)
        assert checks["workspace-shared"]["status"] == "error", checks


def test_doctor_settings(t):
    main = repository(t)
    t.image()
    path = user_settings(t, "{}")
    env = fake_codex(t)
    for tool in ["claude", "codex"]:
        integrate(t, tool, **env).ok()
    assert "writable_roots" in doctor(t, **env)["sandbox"]["message"]
    allow_channel(t)
    checks = doctor(t, **env)
    assert [checks[n]["status"] for n in ["enabled", "claude", "codex", "sandbox"]] == ["ok"] * 4, checks
    assert checks["approved"]["status"] == "warning" and "not approved" in checks["approved"]["message"], checks

    def expect(name, status, text, **more):
        check = doctor(t, **{**env, **more})[name]
        assert check["status"] == status and text in check["message"] + check["fix"], check

    in_terminal(t, "task up").ok()
    t.image(initializeCommand="true")
    expect("approved", "warning", "devcontainer.json")
    on_host(t.ws, t, "config", "--unset", "dcforge.tasks")
    expect("enabled", "error", "dcforge integrate")
    on_host(t.ws, t, "config", "dcforge.tasks", "true")
    with open(path) as f:
        text = f.read()
    changed = json.loads(text)
    t.write({path: {**changed, "sandbox": {"enabled": True}}})
    expect("sandbox", "error", "dcforge integrate claude")
    del changed["hooks"]["SessionStart"]
    t.write({path: changed})
    expect("claude", "error", "hooks.SessionStart")
    t.write({path: "{"})
    expect("claude", "error", "settings.json")
    t.write({path: text})
    bridge = f"{t.env['DCFORGE_CONFIG_DIR']}/claude-bridge"
    with open(bridge) as f:
        script = f.read()
    t.write({bridge: script.replace("dcforge='", "dcforge='/gone")})
    expect("claude", "error", "dcforge integrate claude")
    os.remove(bridge)
    expect("claude", "error", "claude-bridge")
    t.write({f"{t.env['CODEX_HOME']}/config.toml": 'sandbox_mode = "read-only"\n'})
    expect("sandbox", "warning", "read-only")
    fake_codex(t, "untrusted")
    expect("codex", "error", "/hooks")
    os.remove(f"{t.env['CODEX_HOME']}/hooks.json")
    expect("codex", "error", "dcforge integrate codex")
    on_host(t.ws, t, "config", "commit.gpgSign", "true")
    expect("git", "warning", "sign")
    on_host(t.ws, t, "config", "commit.gpgSign", "false")
    expect("git", "ok", "")
    t.ws = main
    expect("git", "warning", "worktree")
