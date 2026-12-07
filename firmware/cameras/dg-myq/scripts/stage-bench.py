#!/usr/bin/env python3
"""Stage an ARM daemon for a bench check over an existing maintenance SSH login."""
import argparse
import hashlib
from pathlib import Path
import re
import shlex
import subprocess


CHUNK_SIZE = 240 * 1024
MAX_DAEMON = 1024 * 1024
MEDIA_LOADER = Path(__file__).resolve().parents[1] / "firmware" / "load-media"


def stage(ssh, daemon):
    def run(command, data=b""):
        return subprocess.run(
            [*ssh, command], input=data, capture_output=True, check=True, timeout=45,
        ).stdout

    def send(target, data):
        digest = hashlib.sha256(data).hexdigest()
        run(
            "set -eu; (ulimit -f 480; cat > " + shlex.quote(target) + "); "
            'test "$(/oyc/dg-myq-cam sha256 ' + shlex.quote(target) + ')" = ' + digest
            + " || { printf 'Camera chunk verification failed\n' >&2; exit 1; }",
            data,
        )

    work = run("umask 077; mktemp -d /tmp/oyc-bench.XXXXXX").decode("ascii").strip()
    if not re.fullmatch(r"/tmp/oyc-bench\.[A-Za-z0-9]{6}", work):
        raise ValueError("unexpected temporary directory returned by the camera")
    try:
        parts = []
        for offset in range(0, len(daemon), CHUNK_SIZE):
            part = f"{work}/part{len(parts)}"
            send(part, daemon[offset:offset + CHUNK_SIZE])
            parts.append(part)
        loader = f"{work}/load-media"
        send(loader, MEDIA_LOADER.read_bytes())
        executable = f"{work}/dg-myq-cam"
        inputs = shlex.join(parts)
        run(f"cat {inputs} > {executable}")
        if hashlib.sha256(run(f"cat {executable}")).digest() != hashlib.sha256(daemon).digest():
            raise RuntimeError("assembled camera daemon checksum mismatch")
        run(
            f"set -eu; chmod 700 {executable} {loader}; "
            f"timeout -t 10 {executable} check; "
            f"rm {inputs}"
        )
    except (Exception, KeyboardInterrupt):
        try:
            run(f"rm -r {work}")
        except (OSError, subprocess.SubprocessError):
            raise RuntimeError(f"could not clean up the staging directory {work}") from None
        raise
    return work


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("camera_host", help="camera hostname, IPv4 address or SSH alias")
    parser.add_argument("daemon", type=Path, help="built ARM DG-MYQ daemon")
    parser.add_argument("--port", type=int, default=2222)
    parser.add_argument("--ssh-config", type=Path)
    args = parser.parse_args()
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", args.camera_host):
        parser.error("invalid camera host")
    if not 1 <= args.port <= 65535:
        parser.error("invalid SSH port")

    ssh = [
        "ssh", "-T", "-S", "none", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes",
        "-oClearAllForwardings=yes", "-oConnectTimeout=8",
        "-oServerAliveInterval=5", "-oServerAliveCountMax=2",
        "-p", str(args.port),
    ]
    if args.ssh_config:
        ssh.extend(("-F", str(args.ssh_config)))
    ssh.append(f"root@{args.camera_host}")
    try:
        with args.daemon.open("rb") as binary:
            daemon = binary.read(MAX_DAEMON + 1)
        if (len(daemon) < 52 or len(daemon) > MAX_DAEMON
                or not daemon.startswith(b"\x7fELF\x01\x01\x01")
                or daemon[18:20] != b"\x28\x00"):
            raise ValueError("expected an ARM ELF32 daemon of at most 1 MiB")
        print(stage(ssh, daemon))
    except subprocess.CalledProcessError as error:
        parser.exit(1, f"Camera staging failed: {error.stderr.decode(errors='replace').strip()}\n")
    except subprocess.TimeoutExpired:
        parser.exit(1, "Camera staging timed out\n")
    except KeyboardInterrupt:
        parser.exit(130, "Camera staging interrupted\n")
    except (OSError, RuntimeError, ValueError) as error:
        parser.exit(1, f"Camera staging failed: {error}\n")


if __name__ == "__main__":
    main()
