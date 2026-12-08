"""Exec bridge client: soro's `exec_prefix` for Harbor environments.

soro runs `python bridge_client.py <port> <argv...>`; this forwards the argv (as one shell command),
its stdin and a timeout to the Harbor agent process, which runs it through `environment.exec`, and
relays stdout/stderr (binary-safe) and the exit code back. Standard library only.
"""
import json, os, shlex, socket, struct, sys


def main():
    port, argv = int(sys.argv[1]), sys.argv[2:]
    data = b"" if sys.stdin is None or sys.stdin.isatty() else sys.stdin.buffer.read()
    timeout = int(os.environ.get("SORO_BRIDGE_TIMEOUT", "900"))
    header = json.dumps({"command": shlex.join(argv), "stdin": len(data), "timeout": timeout}).encode()
    with socket.create_connection(("127.0.0.1", port)) as s:
        s.sendall(struct.pack(">I", len(header)) + header + data)
        f = s.makefile("rb")
        n = struct.unpack(">I", f.read(4))[0]
        resp = json.loads(f.read(n))
        out, err = f.read(resp["stdout"]), f.read(resp["stderr"])
    sys.stdout.buffer.write(out)
    sys.stdout.buffer.flush()
    sys.stderr.buffer.write(err)
    sys.stderr.buffer.flush()
    code = resp["code"]
    sys.exit(124 if code is None else code)


if __name__ == "__main__":
    main()
