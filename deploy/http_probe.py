"""Bound HTTP probes, including DNS, TLS, headers and body, to one deadline."""

from base64 import b64decode, b64encode
from concurrent.futures import ThreadPoolExecutor
from functools import partial
from http.client import HTTPException
import json
from pathlib import Path
import subprocess
import sys
from urllib.error import HTTPError, URLError
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def fetch_probes(probes, timeout, *, socket_timeout=None):
    # A socket timeout measures inactivity. The process deadline also covers a
    # slow DNS lookup or a response that keeps making small amounts of progress.
    request = json.dumps([probes, socket_timeout if socket_timeout is not None else timeout]).encode()
    try:
        result = subprocess.run(
            [sys.executable, "-I", "-B", str(Path(__file__).resolve())],
            input=request, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        raise TimeoutError("HTTP probe deadline expired") from None
    if result.returncode != 0:
        raise ValueError("invalid HTTP probe result")
    records = json.loads(result.stdout)
    if len(records) != len(probes):
        raise ValueError("incomplete HTTP probe results")
    replies = []
    for (url, _, max_bytes), (status, encoded) in zip(probes, records):
        if status == "unreachable":
            raise URLError("HTTP probe transport unavailable")
        if status == "invalid":
            raise ValueError("invalid or oversized HTTP probe response")
        if not 200 <= status <= 299:
            raise HTTPError(url, status, "HTTP probe failed", {}, None)
        body = b64decode(encoded, validate=True)
        if len(body) > max_bytes:
            raise ValueError("invalid HTTP probe result")
        replies.append((status, body))
    return replies


def fetch_probe(url, headers, max_bytes, timeout):
    reply, = fetch_probes([(url, headers, max_bytes)], timeout)
    return reply


def receive_probe(probe, *, timeout):
    url, headers, max_bytes = probe
    # Disable ambient proxies and redirects so only the configured origin gets
    # the credential. urllib retains the system's TLS certificate checks.
    opener = build_opener(ProxyHandler({}), NoRedirect())
    try:
        with opener.open(Request(url, headers=headers), timeout=timeout) as response:
            status = response.status
            body = response.read(max_bytes + 1) if max_bytes else b""
            if len(body) > max_bytes or (max_bytes and response.length not in (None, 0)):
                return "invalid", ""
    except HTTPError as error:
        with error:
            status, body = error.code, b""
    except OSError:
        return "unreachable", ""
    except (HTTPException, ValueError):
        return "invalid", ""
    return status, b64encode(body).decode("ascii")


def main():
    probes, timeout = json.load(sys.stdin)
    receive = partial(receive_probe, timeout=timeout)
    if len(probes) == 1:
        json.dump([receive(probes[0])], sys.stdout)
    else:
        with ThreadPoolExecutor(max_workers=16) as pool:
            json.dump(list(pool.map(receive, probes)), sys.stdout)


if __name__ == "__main__":
    main()
