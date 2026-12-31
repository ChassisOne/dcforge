"""Git worktrees: https://github.com/devcontainers/cli/issues/796"""

import os

GIT = ["-c", "user.name=t", "-c", "user.email=t@localhost", "-c", "init.defaultBranch=main"]


def repository(t, tree="tree", relative=False):
    """Creates a repository in `main` and a worktree, which becomes the workspace folder."""
    main, t.ws = os.path.join(t.folder, "main"), os.path.join(t.folder, tree)
    t.sh("git", *GIT, "init", "-q", main, check=True)
    t.write({"file": "1\n"}, main)
    t.sh("git", "-C", main, "add", ".", check=True)
    t.sh("git", *GIT, "-C", main, "commit", "-qm", "one", check=True)
    t.sh("git", "-C", main, "worktree", "add", "-q", "-b", "side", t.ws, check=True)
    if relative:  # Like --relative-paths, which needs Git 2.48.
        git_dir = os.path.join(main, ".git/worktrees", os.path.basename(tree))
        with open(os.path.join(t.ws, ".git"), "w") as f:
            f.write(f"gitdir: {os.path.relpath(git_dir, t.ws)}\n")
    return main


def state(main):
    """The files of the repository that configure it and its worktrees."""
    files = {}
    for folder, folders, names in os.walk(os.path.join(main, ".git")):
        if "logs" in folders:
            folders.remove("logs")
        if os.path.basename(folder) == "dcforge":  # The links for tasks.
            continue
        for name in names:
            if name in ["config", "commondir", "gitdir", "HEAD", "locked"]:
                with open(os.path.join(folder, name)) as f:
                    files[os.path.join(folder, name)] = f.read()
    return files


def check_git(t, main, before):
    # The containers of some tests run as root, or with another user than the owner on the host.
    git = "git -c safe.directory='*'"
    assert t.exec(f"{git} status --porcelain --untracked-files=no && {git} branch --show-current") == "side"
    t.exec(f"echo 2 > file && {git} commit -qam two")
    log = t.sh("git", "-c", "safe.directory=*", "-C", main, "log", "--format=%s", "side", check=True).out
    assert log == "two\none\n", log
    assert state(main) == before


def test_worktree_absolute(t):
    main = repository(t)
    before = state(main)
    t.image(remoteUser="dev")
    up = t.cli("up").ok().json
    assert up["remoteWorkspaceFolder"] == "/workspaces/tree", up
    check_git(t, main, before)


def test_worktree_nested(t):
    """Like the worktrees of some AI agents: in a folder of the main one, and several at the same time."""
    main = repository(t, "main/.agents/tree")
    before = state(main)
    t.image(remoteUser="dev")
    t.cli("up").ok()
    check_git(t, main, before)


def test_worktree_subfolder(t):
    main = repository(t)
    before, tree = state(main), t.ws
    t.ws = os.path.join(tree, "sub")
    t.image()
    assert t.cli("up").ok().json["remoteWorkspaceFolder"] == "/workspaces/tree/sub"
    assert t.exec("git -c safe.directory='*' rev-parse --show-prefix") == "sub/"
    assert state(main) == before


def test_worktree_relative(t):
    main = repository(t, relative=True)
    before = state(main)
    t.image(remoteUser="dev")
    t.cli("up").ok()
    check_git(t, main, before)


def test_worktree_relative_nested(t):
    """The path ends at the root folder. Not mounted there, but there is a hint for the option."""
    main = repository(t, "main/.agents/tree", relative=True)
    before = state(main)
    t.image(remoteUser="dev")
    up = t.cli("up").ok()
    assert "--mount-git-worktree-common-dir" in up.err
    t.exec("! test -e /.git")
    option = "--mount-git-worktree-common-dir"
    t.cli("up", "--remove-existing-container", option).ok()
    git = "git -c safe.directory='*' branch --show-current"
    assert t.cli("exec", option, "sh", "-c", git).ok().out.strip() == "side"
    assert state(main) == before


def test_worktree_option(t):
    """Without the mount if the option is set to false, or if there is one already."""
    main = repository(t)
    t.image()
    container = t.cli("up", "--mount-git-worktree-common-dir=false").ok().json["containerId"]
    # Podman's image adds /proc to every container.
    mounts = [m for m in t.inspect(container)["Mounts"] if m["Destination"] != "/proc"]
    assert len(mounts) == 1, mounts
    t.image(runArgs=["-v", f"{main}/.git:{main}/.git"])
    t.cli("up", "--remove-existing-container").ok()
    assert t.exec("git -c safe.directory='*' branch --show-current") == "side"
    # Also not when the workspace is not a worktree.
    t.ws = main
    t.image()
    container = t.cli("up").ok().json["containerId"]
    # Podman's image adds /proc to every container.
    mounts = [m for m in t.inspect(container)["Mounts"] if m["Destination"] != "/proc"]
    assert len(mounts) == 1, mounts


def test_worktree_dockerfile(t):
    main = repository(t)
    before = state(main)
    t.write({".devcontainer/Dockerfile": f"FROM {t.base}\n"})
    t.image(image=None, build={"dockerfile": "Dockerfile"}, workspaceFolder="/code", remoteUser="dev",
            workspaceMount="source=${localWorkspaceFolder},target=/code,type=bind")
    t.cli("up").ok()
    check_git(t, main, before)


def test_worktree_compose(t):
    main = repository(t)
    before = state(main)
    t.compose(remoteUser="dev")
    t.cli("up").ok()
    check_git(t, main, before)
    container = t.containers()[0]["Id"]
    t.docker("stop", "-t", "0", container)
    assert t.cli("up").ok().json["containerId"] == container
    assert t.exec("git -c safe.directory='*' branch --show-current") == "side"
