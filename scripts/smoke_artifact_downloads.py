"""Verify artifact backpressure, download isolation, and worker recovery from storage stalls."""

import argparse
from contextlib import ExitStack
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from io import BytesIO
import json
from pathlib import Path
from secrets import token_hex, token_urlsafe
from tempfile import TemporaryDirectory
from threading import Event
from urllib.parse import urlsplit
import wave

from postgres_tools import postgres_bin
from smoke_account_usage import project_fixture_database
from smoke_cell_faults import Connector, ConnectorHandler, eventually, serve
from smoke_connector_recovery import wait_for_status
from smoke_event_archives import slow_download
from smoke_workflow_contract import HOST, call, command, loopback_port, ready, rehearse, service

DURATION = 30
MAX_AUDIO_BYTES = 8 * 1024 * 1024


class AudioConnectorHandler(ConnectorHandler):
    def do_GET(self):
        if not self.path.endswith("/artifacts/0"):
            return super().do_GET()
        request = self.path.split("/")[3]
        with self.server.lock:
            known = request in self.server.jobs
        if known and self.authorized():
            return self.reply(200, self.server.audio, "audio/wav")
        return self.reply(404, {})


class FaultedStorage(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, status, data=b""):
        assert self.headers.get("Authorization") == "Bearer " + self.server.secret
        self.send_response(status)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if data:
            try:
                self.wfile.write(data)
            except (BrokenPipeError, ConnectionResetError):
                pass

    def do_GET(self):
        assert self.path.endswith("/" + "0" * 32)
        if self.server.hold.is_set():
            self.server.probe_started.set()
            self.server.release.wait(30)
        if self.server.unavailable.is_set():
            return self.reply(503)
        return self.reply(200, b"TokenCraft managed storage v1")

    def do_PUT(self):
        self.server.put_attempted.set()
        self.reply(503)

    def do_DELETE(self):
        assert self.path.endswith("/" + self.server.delete_key)
        if self.server.hold.is_set():
            self.server.cleanup_started.set()
            self.server.release.wait(30)
            return self.reply(503)
        self.reply(204)


def verify_interrupted_maintenance(gateway, directory, settings, sql):
    server = ThreadingHTTPServer((HOST, 0), FaultedStorage)
    server.secret, server.delete_key = token_urlsafe(32), "1" * 32
    server.unavailable, server.hold, server.release = Event(), Event(), Event()
    server.put_attempted, server.probe_started, server.cleanup_started = Event(), Event(), Event()
    origin = f"http://{HOST}:{server.server_port}"
    target = "sc_" + sha256((origin + "/").encode()).hexdigest()
    port = loopback_port()
    worker = dict(settings, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(port),
                  TOKENCRAFT_MANAGED_STORAGE_ORIGIN=origin, TOKENCRAFT_MANAGED_STORAGE_SECRET=server.secret)
    probe = {"Authorization": f"Bearer {settings['TOKENCRAFT_CAPACITY_TOKEN']}"}

    def storage_unavailable():
        capacity, _ = call(port, "/internal/capacity", 200, headers=probe)
        return capacity["checks"]["artifact_storage"] == "unavailable"

    def cleanup_leased():
        return sql("SELECT deleting AND cleanup_at > now() FROM gateway_managed_files WHERE object_key = :'key'",
                   key=server.delete_key) == "t"

    with serve(server):
        try:
            with service("managed-interrupted-maintenance", [gateway], directory, worker,
                         lambda: ready(port)) as child:
                server.unavailable.set()
                eventually(storage_unavailable, "worker capacity to observe the storage outage", timeout=12)
                assert not server.put_attempted.is_set(), "an unavailable probe attempted a marker write"
                server.unavailable.clear()
                eventually(lambda: not storage_unavailable(), "worker capacity to observe recovery", timeout=12)
                server.hold.set()
                assert server.probe_started.wait(8), "storage probe did not reach the held request"
                eventually(storage_unavailable, "the stalled probe to reach its deadline", timeout=7)
                server.probe_started.clear()
                assert server.probe_started.wait(8), "storage probe did not retry the held request"
                sql("INSERT INTO gateway_managed_files (object_key, target, cleanup_at) "
                    "VALUES (:'key', :'target', now() - interval '1 second')",
                    key=server.delete_key, target=target)
                assert server.cleanup_started.wait(5), "cleanup did not reach the held request"
                assert cleanup_leased()
                child.terminate()
                assert child.wait(timeout=3) == 0, "worker did not drain cleanly"
            assert cleanup_leased()
        finally:
            server.hold.clear()
            server.unavailable.clear()
            server.release.set()

        with service("managed-restarted-maintenance", [gateway], directory, worker, lambda: ready(port)):
            assert cleanup_leased()
            sql("UPDATE gateway_managed_files SET cleanup_at = now() - interval '1 second' WHERE object_key = :'key'",
                key=server.delete_key)
            eventually(lambda: sql("SELECT count(*) FROM gateway_managed_files WHERE object_key = :'key'",
                                   key=server.delete_key) == "0", "cleanup to retry after the lease expired", timeout=8)
    print("PASS a failed probe skipped the marker write, storage stalls allowed a clean drain, "
          "and a replacement worker retried the leased cleanup")


def make_audio():
    output = BytesIO()
    with wave.open(output, "wb") as data:
        data.setnchannels(2)
        data.setsampwidth(2)
        data.setframerate(48000)
        data.writeframes(bytes(48000 * 4 * DURATION))
    return output.getvalue()


def verify(gateway, directory, settings, session, account, project):
    port, worker_port = int(settings["API_GATEWAY_PORT"]), loopback_port()
    with ExitStack() as stack:
        connector = Connector()
        connector.RequestHandlerClass = AudioConnectorHandler
        connector.audio = make_audio()
        stack.enter_context(serve(connector))
        bindings = directory / "audio-bindings.json"
        bindings.write_text(json.dumps({"version": 1, "bindings": [{
            "name": "audio", "revision": "transfer-fixture",
            "origin": f"http://{HOST}:{connector.server_port}/", "token_env": "TOKENCRAFT_CONNECTOR_TOKEN_AUDIO",
        }]}))
        catalog = directory / "audio-catalog.json"
        catalog.write_text(json.dumps({"version": 1, "offers": [{
            "id": "fixture_audio", "provider": "self_hosted", "model": "fixture_audio", "adapter": "connector_queue",
            "upstream_model": "fixture-audio", "local_binding": "audio",
            "pricing": {"kind": "audio", "usd_nanos_per_second": 0, "durations_seconds": [DURATION], "format": "wav"},
        }]}))
        archive = directory / "content-archive"
        archive.mkdir(mode=0o700)
        settings = dict(settings, TOKENCRAFT_CONTENT_ARCHIVE_DIR=str(archive), TOKENCRAFT_CORE_CATALOG=str(catalog),
                        TOKENCRAFT_CONNECTORS=str(bindings), TOKENCRAFT_CONNECTOR_TOKEN_AUDIO=connector.token)
        settings.pop("TOKENCRAFT_LOCAL_CHAT_BINDINGS", None)
        stack.enter_context(service("artifact-api", [gateway], directory, settings, lambda: ready(port)))
        worker = dict(settings, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port))
        stack.enter_context(service("artifact-worker", [gateway], directory, worker, lambda: ready(worker_port)))

        def key(client):
            row, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}", 201,
                          method="POST", headers=session, body={"name": client, "client_ref": client,
                                                               "scopes": ["requests:submit", "requests:read"]})
            return {"Authorization": "Bearer " + row["token"]}

        auth, sibling = key("client-a"), key("client-b")

        def submit():
            return call(port, "/v1/audio", 202, method="POST",
                        headers={**auth, "Idempotency-Key": token_hex(16)}, body={
                            "task": "text_to_music", "model": "fixture_audio", "prompt": "Synthetic audio fixture",
                            "duration_seconds": DURATION,
                        })[0]

        def read(path, status=200):
            return call(port, path, status, headers=auth, max_bytes=MAX_AUDIO_BYTES)

        def saturated(path):
            body, headers = read(path, (200, 503))
            assert isinstance(body, dict), "An extra artifact download started while responses were held"
            assert body["error"]["code"] == "artifact_download_capacity"
            assert headers["Retry-After"] == "2"
            assert headers["Cache-Control"] == "private, no-store"

        def exact(path, status=200):
            body, headers = read(path, status)
            if isinstance(body, dict):
                return False
            assert body == connector.audio
            assert headers["Content-Type"] == "audio/wav"
            assert headers["X-TokenCraft-Content-Sha256"] == sha256(body).hexdigest()
            return True

        first = submit()
        wait_for_status(port, first, auth, "succeeded", 18)
        base = f"/v1/requests/{first['id']}"
        warm = base + "/artifacts/0"
        assert exact(warm)
        with ExitStack() as readers:
            for _ in range(7):
                readers.enter_context(slow_download(port, warm, auth))
            with slow_download(port, warm, auth):
                saturated(warm)
                saturated(f"/v1/model-requests/{first['id']}/artifacts/0")
                call(port, warm, 401)
                second = submit()
                call(port, second["status_url"], 200, headers=auth)
            eventually(lambda: exact(warm, (200, 503)), "download after one reader disconnects", timeout=5)
        wait_for_status(port, second, auth, "succeeded", 18)
        call(port, warm, 404, headers=sibling)
        print("PASS warm responses held their download slots and left new requests available")

        db = urlsplit(settings["DATABASE_URL"])
        env = dict(PATH=settings["PATH"], PGHOST=db.hostname, PGPORT=str(db.port), PGUSER=db.username,
                   PGPASSWORD=db.password, PGDATABASE=db.path.lstrip("/"))
        sql = directory / "expire-warm-window.sql"
        sql.write_text("UPDATE gateway_content_history SET archive_at = now() - interval '1 second' "
                       "WHERE request_id = :'request';\n")
        command(postgres_bin() / "psql", "-XqAtw", "-v", "ON_ERROR_STOP=1", "-v", f"request={first['id']}",
                "-f", sql, cwd=directory, env=env)
        history = base + "/content"
        eventually(lambda: call(port, history, 200, headers=auth)[0]["phase"] == "archived",
                   "media archived on the worker", timeout=18)
        archived = history + "/artifacts/0"
        with slow_download(port, archived, auth):
            with slow_download(port, archived, auth):
                saturated(archived)
                call(port, archived, 404, headers=sibling)
                assert exact(f"/v1/requests/{second['id']}/artifacts/0")
            eventually(lambda: exact(archived, (200, 503)), "retained download after disconnect", timeout=5)
        assert connector.jobs == {first["id"]: 1, second["id"]: 1}
    print("PASS retained downloads had their own slots and preserved bytes and client scope")


def verify_with_maintenance(gateway, directory, settings, session, account, project, *, owner):
    sql, _, _ = project_fixture_database(directory, owner)
    verify_interrupted_maintenance(gateway, directory, settings, sql)
    verify(gateway, directory, settings, session, account, project)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-artifact-downloads-") as directory:
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(directory), verification=verify_with_maintenance, with_owner=True)


if __name__ == "__main__":
    main()
