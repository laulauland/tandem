"""Run from the repo root with uv run python testing/kubernetes/bench.py [--keep]."""

import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
import contextlib
import http.client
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
POD = "pod/tandem-0"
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
    kubectl("rollout", "status", "statefulset/tandem", "--timeout=90s")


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


def wait_for(check, description, timeout=90, interval=0.1):
    deadline = monotonic() + timeout
    while monotonic() < deadline:
        if check():
            return monotonic()
        sleep(interval)
    raise TimeoutError(description)


def serving(port):
    try:
        return request(port, "/healthz", timeout=0.5) == (200, b"ok\n")
    except (OSError, http.client.HTTPException):
        return False


def pod():
    return json.loads(kubectl("get", POD, "-o", "json"))


def pod_uid():
    return kubectl("get", POD, "--ignore-not-found", "-o", "jsonpath={.metadata.uid}")


def replace(port, change):
    """Sample through the Service, including endpoint removal and re-admission."""
    before = pod()
    assert serving(port)
    with ThreadPoolExecutor(1) as pool:
        task = pool.submit(change, before)
        down = wait_for(lambda: not serving(port), "Service never went down")
        task.result()
        # The kubelet can restart a killed container before the pod is deleted.
        # That container still has the old cache, so wait for the new pod.
        wait_for(lambda: pod_uid() not in ("", before["metadata"]["uid"]), "pod not replaced")
        up = wait_for(lambda: serving(port), "Service did not return")
    return up - down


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


def publish(port, name, data):
    return request(port, f"{API}/workspaces/{name}/snapshot", {
        "baseRev": "main", "expectedVersion": 0,
        "changes": [{"action": "upsert", "path": "data.bin",
                     "contentBase64": base64.b64encode(data).decode()}],
    })


def crash(port):
    # Each publish gets a new workspace so a later write cannot mask a lost one.
    acks = [[] for _ in range(3)]
    stop = threading.Event()
    killing = threading.Event()

    def writer(index):
        while not stop.is_set():
            name = f"client-{index}-{len(acks[index])}"
            data = os.urandom(64 << 10)
            try:
                status, body = publish(port, name, data)
            except (OSError, http.client.HTTPException):
                if not killing.is_set():
                    raise
                return
            assert status == 200, (name, status)
            acks[index].append((name, json.loads(body)["commitId"], data))

    def kill(before):
        # Kill PID 1 on this kind node before deleting the pod. Force-deleting
        # a StatefulSet pod in the API alone does not fence its process.
        cid = before["status"]["containerStatuses"][0]["containerID"]
        killing.set()
        run("docker", "exec", CLUSTER + "-control-plane", "ctr", "-n", "k8s.io",
            "tasks", "kill", "--signal", "SIGKILL", cid.removeprefix("containerd://"))
        stop.set()
        kubectl("delete", POD, "--wait=false")

    with ThreadPoolExecutor(len(acks)) as pool:
        tasks = [pool.submit(writer, i) for i in range(len(acks))]
        try:
            wait_for(lambda: all(len(a) >= 2 for a in acks), "writers did not start", 15)
            gap = replace(port, kill)
        finally:
            stop.set()
        for task in tasks:
            task.result()
    for client in acks:
        for name, commit, data in client:
            check_file(port, f"workspace:{name}", data)
            check_file(port, commit, data)
    print(f"SIGKILL: {gap:.2f}s unavailable, verified {list(map(len, acks))} acknowledgements")


@contextlib.contextmanager
def direct_ports():
    # Keep probing and publishing directly when readiness removes the endpoint.
    cmd = kubectl_command("port-forward", "--address=127.0.0.1", POD, ":9464", ":13013")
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
    before = pod()["status"]["containerStatuses"][0]["containerID"]
    with direct_ports() as (ops, api):
        check_ops(ops, True)
        check_file(api, "main", data)
        start = monotonic()
        kubectl("scale", "deployment/minio", "--replicas=0")
        kubectl("wait", "--for=delete", "pod", "-l", "app=minio", "--timeout=60s")
        with ThreadPoolExecutor(1) as pool:
            attempt = pool.submit(publish, api, "offline", b"unavailable")
            down = wait_for(lambda: request(ops, "/readyz")[0] == 503,
                            "readiness stayed up", timeout=50, interval=0.5)
            assert down - start >= 29, "last successful probe expired too soon"
            check_ops(ops, False)
            wait_for(lambda: not serving(port), "Service still routing", 10)
            status, _ = attempt.result()
            assert 500 <= status < 600, status
        resume = monotonic()
        kubectl("scale", "deployment/minio", "--replicas=1")
        up = wait_for(lambda: request(ops, "/readyz")[0] == 200,
                      "readiness stayed down", timeout=45, interval=0.5)
        check_ops(ops, True)
    assert before == pod()["status"]["containerStatuses"][0]["containerID"]
    wait_for(lambda: serving(port), "Service did not return")
    check_file(port, "main", data)
    status_after, _ = publish(port, "online", b"recovered")
    assert status_after == 200, status_after
    check_file(port, "workspace:online", b"recovered")
    print(f"S3: HTTP {status}, unready in {down-start:.2f}s, recovered in {up-resume:.2f}s")


def scenarios(port, work):
    wait_for(lambda: serving(port), "no initial endpoint")
    data = seed(port, work)
    gap = replace(port, lambda _: kubectl("delete", POD, "--wait=false"))
    check_file(port, "main", data)
    print(f"Graceful cold replacement: {gap:.2f}s unavailable")
    crash(port)
    outage(port, data)
    gap = replace(port, lambda _: kubectl("set", "env", "statefulset/tandem",
                                         "TANDEM_COMPACT_INTERVAL_SECS=7200"))
    check_file(port, "main", data)
    check_file(port, "workspace:online", b"recovered")
    print(f"Config rollout: {gap:.2f}s unavailable")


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
