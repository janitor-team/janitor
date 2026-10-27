#!/usr/bin/env python3
"""Start a service image next to postgres and redis and check that it answers.

Usage: startup-check.py SUFFIX IMAGE

Uses podman, or docker if there is no podman. Set CONTAINER_ENGINE to pick.
"""

import http.client
import http.server
import os
import shutil
import subprocess
import sys
import threading
import time
import urllib.parse
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
ENGINE = os.environ.get("CONTAINER_ENGINE") or shutil.which("podman") or "docker"
CONFIG = "--config=/ci/janitor.conf"

# Arguments and health routes (PORT/PATH) for each image.
SERVICES = {
    "archive": (
        [CONFIG, "--dists-directory=/tmp/dists", "--no-gpg"],
        ["9914/health", "9914/ready"],
    ),
    "auto_upload": ([CONFIG], ["9933/metrics"]),
    "bzr_store": ([CONFIG, "--vcs-path=/bzr"], ["9929/health", "9929/ready", "9930/"]),
    "cupboard": ([CONFIG], ["8081/health", "8081/ready", "8091/cupboard/"]),
    "differ": ([CONFIG, "--cache-path=/tmp/cache"], ["9920/health", "9920/ready"]),
    "git_store": ([CONFIG, "--vcs-path=/git"], ["9923/health", "9923/ready", "9924/"]),
    "ognibuild_dep": ([], ["9934/health", "9934/ready"]),
    "publish": ([CONFIG], ["9912/health", "9912/ready"]),
    "runner": (
        [CONFIG, "--public-vcs-location=http://127.0.0.1:9924/"],
        ["9911/health", "9911/ready", "9919/health/live"],
    ),
    "site": ([CONFIG], ["8080/health", "8090/"]),
    "worker": (["--base-url=http://127.0.0.1:9/", "--loop"], ["9821/health"]),
}

DEBVERSION = "postgresql-16-debversion"
MERGE_EMAIL = HERE.parent / "mail-filter/tests/data/github-merged-email.txt"
MERGE_PROPOSAL_URL = "https://github.com/UbuntuBudgie/budgie-desktop/pull/78"


class CheckFailed(Exception):
    """The image did not start or did not answer."""

    def __init__(self, message: str, logs_of: str) -> None:
        """Fail with MESSAGE, naming the container whose logs explain it."""
        super().__init__(message)
        self.logs_of = logs_of


def engine(*args: str, **kwargs) -> None:
    """Run the container engine without output, raising on a non-zero exit."""
    subprocess.run([ENGINE, *args], check=True, stdout=subprocess.DEVNULL, **kwargs)


def running(name: str) -> bool:
    """Tell whether container NAME is still running."""
    result = subprocess.run(
        [ENGINE, "inspect", "--format={{.State.Running}}", name],
        capture_output=True,
        text=True,
    )
    return result.stdout.strip() == "true"


def probe(url: str, name: str) -> None:
    """Try URL up to 60 times until it gives a successful HTTP response."""
    for _ in range(60):
        try:
            with urllib.request.urlopen(url, timeout=5):
                print(f"OK: {url}")
                return
        except (OSError, http.client.HTTPException):
            pass
        if not running(name):
            raise CheckFailed(f"exited before {url} answered", name)
        time.sleep(1)
    raise CheckFailed(f"no successful HTTP response from {url} after 60 tries", name)


def check_mail_filter(image: str, name: str) -> None:
    """Feed the stdin filter a merge email and check it posts the proposal URL."""
    posted = []

    class RefreshHandler(http.server.BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            length = int(self.headers["Content-Length"])
            posted.append(self.rfile.read(length).decode())
            self.send_response(200)
            self.end_headers()

    server = http.server.HTTPServer(("127.0.0.1", 0), RefreshHandler)
    server.timeout = 60
    thread = threading.Thread(target=server.handle_request, daemon=True)
    thread.start()
    refresh_url = f"--refresh-url=http://127.0.0.1:{server.server_port}/"
    try:
        with MERGE_EMAIL.open("rb") as email:
            result = subprocess.run(
                [
                    ENGINE,
                    "run",
                    "--interactive",
                    f"--name={name}",
                    "--network=host",
                    image,
                    refresh_url,
                ],
                stdin=email,
            )
        if result.returncode != 0:
            raise CheckFailed("exited with an error", name)
        thread.join()
    finally:
        server.server_close()
    urls = [
        url for body in posted for url in urllib.parse.parse_qs(body).get("url", [])
    ]
    if urls != [MERGE_PROPOSAL_URL]:
        got = "".join(posted) or "nothing"
        raise CheckFailed(f"no merge proposal URL posted, the stub got: {got}", name)
    print("OK: merge proposal URL posted")


def check_service(image: str, name: str, args: list[str], urls: list[str]) -> None:
    """Start IMAGE with ARGS next to postgres and redis and probe each URL."""
    db = f"{name}-db"
    engine("network", "create", name)
    engine(
        "run",
        "--detach",
        f"--name={db}",
        f"--network={name}",
        "--network-alias=db",
        "--env=POSTGRES_HOST_AUTH_METHOD=trust",
        "docker.io/library/postgres:16",
    )
    engine(
        "run",
        "--detach",
        f"--name={name}-redis",
        f"--network={name}",
        "--network-alias=redis",
        "docker.io/library/redis:7",
    )
    apt_get = ["exec", "--env=DEBIAN_FRONTEND=noninteractive", db, "apt-get", "-qq"]
    engine(*apt_get, "update")
    engine(*apt_get, "install", "--yes", "--no-install-recommends", DEBVERSION)
    for _ in range(60):
        ready = subprocess.run(
            [ENGINE, "exec", db, "pg_isready", "--quiet", "--host=127.0.0.1"]
        )
        if ready.returncode == 0:
            break
        time.sleep(1)
    else:
        raise CheckFailed("postgres not ready after 60 tries", db)
    schema = b"".join(
        (HERE.parent / path).read_bytes()
        for path in ["schema/state.sql", "schema/debian/debian.sql"]
    )
    engine(
        "exec",
        "--interactive",
        db,
        "psql",
        "--quiet",
        "--set=ON_ERROR_STOP=1",
        "--host=127.0.0.1",
        "--username=postgres",
        input=schema,
    )

    ports = sorted({url.split("/", 1)[0] for url in urls})
    engine(
        "run",
        "--detach",
        f"--name={name}",
        f"--network={name}",
        *[f"--publish=127.0.0.1:{port}:{port}" for port in ports],
        f"--volume={HERE}/startup-check.conf:/ci/janitor.conf:ro,z",
        image,
        *args,
    )
    for url in urls:
        probe(f"http://127.0.0.1:{url}", name)
    time.sleep(2)
    if not running(name):
        raise CheckFailed("exited after answering", name)


def cleanup(name: str) -> None:
    """Remove the containers and the network of this check."""
    quiet = {"stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL}
    for container in [name, f"{name}-redis", f"{name}-db"]:
        subprocess.run([ENGINE, "rm", "--force", container], **quiet)
    subprocess.run([ENGINE, "network", "rm", name], **quiet)


def main() -> int:
    """Check the image named on the command line."""
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    suffix, image = sys.argv[1:]
    name = f"startup-check-{os.getpid()}"
    try:
        if suffix == "mail_filter":
            check_mail_filter(image, name)
        elif suffix in SERVICES:
            check_service(image, name, *SERVICES[suffix])
        else:
            print(f"No start-up check for {suffix}")
            return 1
    except CheckFailed as e:
        print(f"FAIL: {suffix}: {e}")
        subprocess.run([ENGINE, "logs", e.logs_of])
        return 1
    finally:
        cleanup(name)
    return 0


if __name__ == "__main__":
    sys.exit(main())
