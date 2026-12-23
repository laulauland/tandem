"""Run from the repo root with uv run python testing/kubernetes/bench.py [--keep]."""

import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
import contextlib
import http.client
import itertools
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import subprocess
import tempfile
import threading
from time import monotonic, sleep

ROOT = Path(__file__).resolve().parents[2]
DEPLOY = ROOT / "deploy/kubernetes"
BINARY = ROOT / "target/release/tandem"
CLUSTER = "tandem-scale"
IMAGE = "tandem:local"
MINIO = "bitnamilegacy/minio:2025.7.23-debian-12-r5"
NODE = "kindest/node:v1.35.0"
DEPLOYMENT = "deployment/tandem"
API = "/repos/demo/api"


def run(*args, **kwargs):
    result = subprocess.run(
        args, text=True, stdout=subprocess.PIPE, check=True, timeout=180, **kwargs
    )
    return result.stdout.strip()


def kubectl_command(*args):
    return ["kubectl", "--cache-dir", os.environ["TMPDIR"] + "/kubectl", *args]


def kubectl(*args, **kwargs):
    return run(*kubectl_command(*args), **kwargs)


def kind(*args, **kwargs):
    return run("mise", "x", "kind@0.31.0", "--", "kind", *args, **kwargs)


def build_image(work):
    # Keep the Docker context small and match the build host's glibc exactly.
    rootfs = work / "image/rootfs"
    rootfs.mkdir(parents=True)
    shutil.copy2(BINARY, rootfs / "tandem")
    libraries = [word for word in run("ldd", BINARY).split() if word.startswith("/")]
    for path in libraries + ["/etc/ssl/certs/ca-certificates.crt"]:
        dest = rootfs / path.lstrip("/")
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(path, dest)
    run("docker", "build", "-q", "--provenance=false", "-t", IMAGE,
        "-f", DEPLOY / "Dockerfile", rootfs.parent)


def deploy(port, work):
    mapping = {"containerPort": 31013, "hostPort": port, "listenAddress": "127.0.0.1"}
    config = {
        "kind": "Cluster",
        "apiVersion": "kind.x-k8s.io/v1alpha4",
        "nodes": [{"role": "control-plane", "extraPortMappings": [mapping]}],
    }
    kind("create", "cluster", "--name", CLUSTER, "--image", NODE, "--config", "-",
         "--wait", "90s", input=json.dumps(config))
    # kind imports all platforms. Export just the one Docker actually has.
    platform = run("docker", "image", "inspect", NODE, "--format", "{{.Os}}/{{.Architecture}}")
    archive = work / "images.tar"
    run("docker", "image", "save", "--platform", platform, "-o", archive, IMAGE, MINIO)
    kind("load", "image-archive", archive, "--name", CLUSTER)

    # Ephemeral local credentials go straight to the API, never argv or a file.
    secret = {
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {"name": "tandem-s3"},
        "stringData": {
            "AWS_ACCESS_KEY_ID": secrets.token_hex(10),
            "AWS_SECRET_ACCESS_KEY": secrets.token_hex(20),
        },
    }
    kubectl("create", "-f", "-", input=json.dumps(secret))
    kubectl("apply", "--dry-run=server", "-k", DEPLOY / "base")
    kubectl("apply", "-f", DEPLOY / "kind/minio.yaml")
    kubectl("rollout", "status", "deployment/minio", "--timeout=90s")
    kubectl("apply", "-k", DEPLOY / "kind")
    settle()
    wait_for(lambda: answers(port), "the node port does not lead to the active pod")


def request(port, path, body=None, timeout=60):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        if body is None:
            conn.request("GET", path)
        else:
            conn.request("POST", path, json.dumps(body), {"Content-Type": "application/json"})
        response = conn.getresponse()
        return response.status, response.read()
    finally:
        conn.close()


def answers(port):
    with contextlib.suppress(OSError, http.client.HTTPException):
        return request(port, "/readyz", timeout=2)[0] == 200


def wait_for(check, description, timeout=90, interval=0.1):
    deadline = monotonic() + timeout
    while monotonic() < deadline:
        if result := check():
            return result
        sleep(interval)
    raise TimeoutError(description)


def pods():
    """Of the server: the name of each pod that is not ending, and if it is ready."""
    items = json.loads(kubectl("get", "pods", "-l", "app=tandem", "-o", "json"))["items"]
    return {
        item["metadata"]["name"]: any(
            condition["type"] == "Ready" and condition["status"] == "True"
            for condition in item["status"].get("conditions", [])
        )
        for item in items
        if "deletionTimestamp" not in item["metadata"]
        and item["status"].get("containerStatuses", [{}])[0].get("started")
    }


def settle(without=()):
    """Wait for one active and one standby pod, and give the name of the active one."""

    def settled():
        found = pods()
        ready = [name for name, is_ready in found.items() if is_ready]
        if len(found) == 2 and len(ready) == 1 and not found.keys() & set(without):
            return ready[0]

    return wait_for(settled, "no pair of one active and one standby pod")


def process_of(pod):
    """The server process. A signal to it gives Kubernetes no chance to help it."""
    status = json.loads(kubectl("get", "pod", pod, "-o", "json"))["status"]
    return status["containerStatuses"][0]["containerID"].removeprefix("containerd://")


def signal(container, name):
    run("docker", "exec", CLUSTER + "-control-plane", "ctr", "-n", "k8s.io",
        "tasks", "kill", "--signal", name, container)


def check_file(port, rev, expected):
    status, actual = request(port, f"{API}/files/data.bin?rev={rev}")
    assert status == 200 and actual == expected, f"{rev}: HTTP {status}, {len(actual)} bytes"


def seed(port, work):
    url = f"http://127.0.0.1:{port}/demo"
    writer = work / "writer"
    config = work / "jj.toml"
    config.write_text("snapshot.max-new-file-size = 100000000\n")
    env = {
        "HOME": str(work), "TMPDIR": str(work), "PATH": os.environ["PATH"],
        "JJ_CONFIG": str(config), "JJ_USER": "Bench", "JJ_EMAIL": "bench@example.invalid",
        "NO_PROXY": "*",
    }
    run(BINARY, "clone", url, writer, "--workspace", "writer", "--create", cwd=work, env=env)
    data = os.urandom(2 << 20)
    (writer / "data.bin").write_bytes(data)
    run(BINARY, "describe", "-m", "seed", cwd=writer, env=env)
    run(BINARY, "land", "workspace:writer", "--server", url, cwd=writer, env=env)
    check_file(port, "main", data)
    return data


def publish(port, name, data, timeout=60):
    return request(port, f"{API}/workspaces/{name}/snapshot", {
        "baseRev": "main", "expectedVersion": 0,
        "changes": [{"action": "upsert", "path": "data.bin",
                     "contentBase64": base64.b64encode(data).decode()}],
    }, timeout)


class Clients:
    """They save all the time, each into a new workspace, so that a later save
    cannot hide a lost one."""

    def __init__(self, port):
        self.port = port
        self.saved = []  # time, workspace, commit, data
        self.failed = 0
        self.stop = threading.Event()

    def save(self, client):
        for number in itertools.count():
            if self.stop.is_set():
                return
            name, data = f"{client}-{number}", os.urandom(16 << 10)
            try:
                status, body = publish(self.port, name, data, timeout=2)
            except (OSError, http.client.HTTPException):
                status = None
            if status == 200:
                self.saved.append((monotonic(), name, json.loads(body)["commitId"], data))
            else:
                # It has no answer or a refusal, so the bucket may have it or not.
                assert status in (None, 502, 503, 504), (name, status, body)
                self.failed += 1
                sleep(0.05)

    def check(self):
        for _, name, commit, data in self.saved:
            check_file(self.port, f"workspace:{name}", data)
            check_file(self.port, commit, data)


@contextlib.contextmanager
def saving(port, name, everything):
    """Report the longest time without an acknowledged save, and check them all."""
    clients = Clients(port)
    with ThreadPoolExecutor(3) as pool:
        tasks = [pool.submit(clients.save, f"{name}-{index}") for index in range(3)]
        try:
            wait_for(lambda: len(clients.saved) > 10, "the clients did not start", 15)
            yield
            count = len(clients.saved)
            wait_for(lambda: len(clients.saved) > count + 10, "the clients did not go on", 15)
        finally:
            clients.stop.set()
        for task in tasks:
            task.result()
    times = sorted(save[0] for save in clients.saved)
    gap = max(after - before for before, after in itertools.pairwise(times))
    clients.check()
    everything.append(clients)
    print(f"{name}: {gap:.2f}s without a save, {len(times)} acknowledged and found, "
          f"{clients.failed} failed", flush=True)


def failovers(port, everything):
    active = settle()
    with saving(port, "drain", everything):
        kubectl("delete", "pod", active, "--wait=false")
        active = settle(without=[active])

    with saving(port, "killed-process", everything):
        # The kubelet starts it again with the same cache, so it does not wait.
        signal(process_of(active), "SIGKILL")
        sleep(3)
        active = settle()

    with saving(port, "lost-pod", everything):
        process = process_of(active)
        kubectl("delete", "pod", active, "--force", "--grace-period=0", "--wait=false")
        signal(process, "SIGKILL")
        active = settle(without=[active])

    with saving(port, "frozen", everything):
        process = process_of(active)
        signal(process, "SIGSTOP")
        wait_for(lambda: any(ready for name, ready in pods().items() if name != active),
                 "no other pod took over", 25)
        signal(process, "SIGCONT")
        assert settle() != active, "a pod that woke up is active again"

    updates(port, everything)


def owner(pod):
    """The replica set of a pod."""
    path = "jsonpath={.metadata.ownerReferences[0].name}"
    return kubectl("get", "pod", pod, "-o", path)


def updates(port, everything):
    active = settle()
    with saving(port, "missing-image", everything):
        kubectl("set", "image", DEPLOYMENT, "tandem=tandem:missing")
        wait_for(lambda: "ErrImageNeverPull" in kubectl("get", "pods"), "no pod has the image")
        sleep(5)
        assert pods() == {active: True}, "the update touched the active pod"

    with saving(port, "good-image", everything):
        kubectl("set", "env", DEPLOYMENT, "TANDEM_COMPACT_INTERVAL_SECS=7200")
        kubectl("set", "image", DEPLOYMENT, "tandem=" + IMAGE)
        assert settle() == active, "the update touched the active pod"
        new = wait_for(
            lambda: next((pod for pod in pods() if owner(pod) != owner(active)), None),
            "no new standby",
        )
        started = "--for=jsonpath={.status.containerStatuses[0].started}=true"
        kubectl("wait", f"pod/{new}", started, "--timeout=60s")
        wait_for(lambda: "standing by" in kubectl("logs", new), "it does not stand by")
        kubectl("scale", "replicaset", owner(active), "--replicas=0")
        assert settle(without=[active]) == new, "a later pod took the lease"


@contextlib.contextmanager
def direct_ports(pod):
    # Keep probing and publishing directly when readiness removes the endpoint.
    cmd = kubectl_command("port-forward", "--address=127.0.0.1", f"pod/{pod}", ":9464", ":13013")
    with subprocess.Popen(cmd, stdout=subprocess.PIPE, text=True) as proc:
        try:
            ports = {}
            for _ in range(2):
                addr, _, remote = proc.stdout.readline().split()[-3:]
                ports[int(remote)] = int(addr.split(":")[1])
            yield ports[9464], ports[13013]
        finally:
            proc.terminate()


def check_ops(ops, ready):
    assert request(ops, "/healthz") == (200, b"ok\n")
    status, body = request(ops, "/readyz")
    assert status == (200 if ready else 503)
    result = json.loads(body)
    assert result["ready"] is ready and bool(result["reasons"]) != ready
    start = monotonic()
    status, metrics = request(ops, "/metrics")
    assert status == 200 and f"tandem_ready {int(ready)}".encode() in metrics.splitlines()
    print(f"Ops: live, ready={ready}, metrics in {(monotonic()-start)*1000:.1f}ms")


def outage(port, data):
    active = settle()
    with direct_ports(active) as (ops, api):
        check_ops(ops, True)
        check_file(api, "main", data)
        start = monotonic()
        kubectl("scale", "deployment/minio", "--replicas=0")
        wait_for(lambda: request(ops, "/readyz")[0] == 503, "readiness stayed up", 30)
        down = monotonic() - start
        check_ops(ops, False)
        status, _ = publish(api, "offline", b"unavailable")
        assert 500 <= status < 600, status
        kubectl("scale", "deployment/minio", "--replicas=1")
        kubectl("rollout", "status", "deployment/minio", "--timeout=90s")
        start = monotonic()
    settle()
    wait_for(lambda: answers(port), "the node port does not lead to the active pod")
    check_file(port, "main", data)
    print(f"S3: HTTP {status}, unready in {down:.2f}s, recovered in {monotonic()-start:.2f}s")


def scenarios(port, work):
    data = seed(port, work)
    everything = []
    failovers(port, everything)
    outage(port, data)
    # Both caches go, so all that is left comes from the bucket.
    old = pods()
    kubectl("delete", "pods", "-l", "app=tandem", "--wait=false")
    settle(without=old)
    wait_for(lambda: answers(port), "the node port does not lead to the active pod")
    check_file(port, "main", data)
    for clients in everything:
        clients.check()
    print(f"Cold start: all {sum(len(c.saved) for c in everything)} saves are there")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--keep", action="store_true", help="keep cluster and kubeconfig")
    args = parser.parse_args()
    if not BINARY.exists():
        parser.error(f"build the release binary first: {BINARY}")
    if not __debug__:
        parser.error("this bench requires Python assertions")
    with contextlib.ExitStack() as cleanup:
        work = Path(cleanup.enter_context(tempfile.TemporaryDirectory(dir=ROOT / "target")))
        config = ROOT / "target" / f"{CLUSTER}.kubeconfig" if args.keep else work / "kubeconfig"
        if config.exists():
            parser.error(f"refusing to overwrite {config}")
        os.environ.update(KUBECONFIG=str(config), TMPDIR=str(work), KIND_EXPERIMENTAL_PROVIDER="docker")
        if CLUSTER in kind("get", "clusters").splitlines():
            parser.error(f"cluster {CLUSTER} already exists")
        if run("docker", "image", "ls", "-q", IMAGE):
            parser.error(f"image {IMAGE} already exists")
        build_image(work)
        cleanup.callback(run, "docker", "image", "rm", IMAGE)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        if args.keep:
            print(f"KUBECONFIG={config}  http://127.0.0.1:{port}")
        else:
            cleanup.callback(kind, "delete", "cluster", "--name", CLUSTER)
        deploy(port, work)
        scenarios(port, work)


if __name__ == "__main__":
    main()
