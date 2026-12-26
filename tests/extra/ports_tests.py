"""`port-forward`: https://github.com/devcontainers/cli/issues/22 and 186"""

import contextlib
import hashlib
import json
import os
import signal
import socket
import subprocess
import threading
import time
import urllib.request

from run import ALPINE, LABEL

HERE = os.path.dirname(os.path.abspath(__file__))
# Answers with the hash of what it gets once the client has sent everything. Only listens on localhost.
SERVER = r"""
import hashlib, socket, sys, threading
def serve(c):
    first = c.recv(1)
    if first == b"D":  # Sends without waiting for the client.
        c.sendall(b"d" * 30000000)
    elif first == b"H":  # Holds the connection.
        c.recv(1)
    elif first == b"N":  # Answers after 3 MB.
        left = 3000000
        while left > 0: left -= len(c.recv(65536))
        c.sendall(b"got it")
        c.recv(1)
    else:
        data = hashlib.sha256()
        while True:
            chunk = c.recv(65536)
            if not chunk: break
            data.update(chunk)
        c.sendall(data.hexdigest().encode())
    c.close()
s = socket.create_server((sys.argv[1], int(sys.argv[2])), family=socket.AF_INET6 if ":" in sys.argv[1] else socket.AF_INET)
while True: threading.Thread(target=serve, args=(s.accept()[0],), daemon=True).start()
"""
TOOLS = ["perl", "python3", "node", "socat", "nc", "bash"]
IMAGE = "dcforge-test/ports"
DOCKERFILE = f"""FROM {ALPINE}
RUN apk add --no-cache perl python3 nodejs socat bash
RUN for t in perl python3 node socat bash; do mkdir -p /only/$t; ln -s $(command -v $t) /only/$t/$t; done; \\
  mkdir /only/nc; ln -s /bin/busybox /only/nc/nc; mv /only/nc.openbsd/nc.openbsd /only/nc.openbsd/nc; \\
  for t in /only/*; do ln -s /bin/busybox $t/grep; ln -s /bin/busybox $t/dd; ln -s /bin/busybox $t/sleep; done
LABEL {LABEL}
"""


@contextlib.contextmanager
def forward(t, *args):
    """Runs the command, and stops it like Ctrl+C at the end."""
    process = subprocess.Popen(t.args("port-forward", *args), env=t.env, text=True,
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    errors = []
    reader = threading.Thread(target=lambda: errors.extend(process.stderr))
    reader.start()
    try:
        line = process.stdout.readline()
        assert line, "".join(errors)
        yield json.loads(line)["forwardedPorts"], process, errors
    finally:
        if process.poll() is None:
            process.send_signal(signal.SIGINT)
        process.wait(10)
        reader.join(10)


def ask(port, data, host="127.0.0.1", timeout=30):
    with socket.create_connection((host, port), timeout=timeout) as c:
        c.sendall(data)
        c.shutdown(socket.SHUT_WR)
        return b"".join(iter(lambda: c.recv(65536), b""))


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def image(t):
    t.docker("build", "-q", "-t", f"{IMAGE}:{t.name}", "-", stdin=DOCKERFILE)
    return ("localhost/" if t.podman else "") + f"{IMAGE}:{t.name}"


def check_transfer(port):
    data = os.urandom(20_000_000)
    assert ask(port, b"U" + data).decode() == hashlib.sha256(data).hexdigest()
    with socket.create_connection(("127.0.0.1", port), timeout=30) as c:
        c.sendall(b"D")  # The client's side stays open.
        assert sum(map(len, iter(lambda: c.recv(65536), b""))) == 30_000_000


def test_ports_config(t):
    """The ports of the configuration with their attributes, for a service of Docker Compose too."""
    name = image(t)
    web, api = free_port(), free_port()
    t.write({"server.py": SERVER, "www/index.html": "hello"})
    db = {"image": name, "command": "python3 /w/server.py 0.0.0.0 5000", "volumes": ["..:/w"], "labels": {"dcforge.test": "1"}}
    t.compose({"db": db}, app={"image": name}, forwardPorts=[web, "db:5000", api],
              portsAttributes={str(web): {"label": "Web", "protocol": "http"}, str(api): {"requireLocalPort": True}},
              postStartCommand=f"(cd www && nohup python3 -m http.server -b 127.0.0.1 {web} >/dev/null 2>&1 &);"
                               f" nohup python3 server.py ::1 {api} >/dev/null 2>&1 & sleep 1")
    t.cli("up").ok()
    with forward(t) as (ports, _, errors):
        assert ports[0] == {"localPort": web, "host": "localhost", "port": web, "label": "Web",
                            "url": f"http://localhost:{web}"}, ports
        started = time.time()
        for _ in range(20):
            assert urllib.request.urlopen(ports[0]["url"], timeout=20).read() == b"hello"
        print(f"      20 requests in {time.time() - started:.2f} s", flush=True)
        check_transfer(ports[1]["localPort"])
        check_transfer(api)
        assert not [e for e in errors if "failed" in e or "Cannot" in e], errors


def test_ports_arguments(t):
    t.image(image=image(t))
    t.write({"server.py": SERVER})
    t.cli("up").ok()
    t.exec("nohup python3 server.py 127.0.0.1 5000 >/dev/null 2>&1 & sleep 1")
    taken, local = free_port(), free_port()
    assert t.cli("port-forward").code == 1  # Nothing is configured.
    assert "Invalid port 'x'" in t.cli("port-forward", "x").err
    with socket.create_server(("127.0.0.1", taken)):
        assert "Cannot listen on port" in t.cli("port-forward", f"{taken}:5000").err
        with forward(t, str(taken)) as (ports, _, _):
            assert ports[0]["localPort"] != taken and ports[0]["port"] == taken
    with forward(t, f"{local}:5000", "0:5001", "nohost.invalid:1") as (ports, _, errors):
        assert ports[0]["localPort"] == local
        expected = hashlib.sha256(b"x").hexdigest().encode()
        assert ask(local, b"Ux") == expected
        assert ask(local, b"Ux", "::1") == expected
        results = []
        threads = [threading.Thread(target=lambda: results.append(ask(local, b"Ux"))) for _ in range(20)]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        assert results == [expected] * 20
        # Nobody listens there, or there is no such host.
        assert ask(ports[1]["localPort"], b"x") == b"" == ask(ports[2]["localPort"], b"x")
        time.sleep(1)
        assert any("5001" in e for e in errors) and any("nohost.invalid" in e for e in errors), errors
    # Nothing remains in the container. With Podman in a container, it can share the processes with other tests.
    for _ in range(90 if t.podman else 1):
        time.sleep(1)
        left = [line for line in t.exec("ps -o args").split("\n")
                if "portForward" in line or "read -r host" in line or "PeerAddr" in line]
        if not left:
            break
    assert not left, left


def test_ports_container_stops(t):
    t.image()
    container = t.cli("up").ok().json["containerId"]
    with forward(t, "0:5000") as (_, process, errors):
        t.docker("stop", "-t", "1", container)
        assert process.wait(20) == 1
    assert any("has stopped" in e for e in errors), errors
    assert "not running" in t.cli("port-forward", "5000").err


def test_ports_helpers(t):
    """What the script does with each of the programs it can use."""
    t.image(image=image(t))
    t.write({"server.py": SERVER})
    container = t.cli("up").ok().json["containerId"]
    t.exec("nohup python3 server.py 127.0.0.1 5000 >/dev/null 2>&1 & sleep 1")
    t.exec("nohup python3 server.py ::1 5001 >/dev/null 2>&1 & sleep 1")
    for path in [os.path.join(HERE, "../../assets/portForward.sh"), "/t/assets/portForward.sh"]:
        if os.path.exists(path):
            with open(path) as f:
                script = f.read()
    data = os.urandom(3_000_000)
    failed = []
    for tool in TOOLS:
        command = [t.options.docker_path, "exec", "-i", "-e", f"PATH=/only/{tool}", container, "/bin/sh", "-c", script]

        def run(line, given, close=True, answer=-1):
            started = time.time()
            process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            timer = threading.Timer(20, process.kill)
            timer.start()
            process.stdin.write(line + given)
            process.stdin.flush()
            if close:
                process.stdin.close()
            out = process.stdout.read(answer)
            if answer >= 0:
                process.kill()
            code = process.wait()
            timer.cancel()
            return out, code, time.time() - started

        # These can't tell the server that the client has sent everything.
        closes_one_side = tool not in ["nc", "bash"]
        results = {
            "exchange": (run(b"localhost 5000\n", b"N" + data, False, 6), b"got it"),
            "second address": (run(b"localhost 5001\n", b"N" + data, False, 6), b"got it"),
            "download": (run(b"localhost 5000\n", b"D", False), b"d" * 30_000_000),
            "refused": (run(b"localhost 5002\n", b"x"), b""),
        }
        if closes_one_side:
            results["upload"] = (run(b"localhost 5000\n", b"U" + data), hashlib.sha256(data).hexdigest().encode())
        for check, ((out, code, seconds), expected) in results.items():
            print(f"      {tool} {check}: {len(out)} bytes, exit code {code}, {seconds:.2f} s", flush=True)
            if out != expected or seconds > 15 or (check == "refused" and not code):
                failed.append(f"{tool}: {check}: {out[:50]} {code} {seconds}")
    assert t.inspect(container)["State"]["Status"] == "running"
    assert not failed, "\n".join(failed)
