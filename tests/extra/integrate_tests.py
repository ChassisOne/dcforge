"""`integrate`: what it changes in the settings of tools, and that the tools work with it."""

import json
import os
import shlex

from bridge_tests import claude_env, claude_line, did_not_run
from run import Skip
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
