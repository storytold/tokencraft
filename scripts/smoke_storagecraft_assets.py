"""Run the asset, download, and workflow rehearsals against a loopback StorageCraft checkout."""

import argparse
from functools import partial
from hashlib import sha256
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from secrets import token_urlsafe
import socket
from tempfile import TemporaryDirectory
from threading import Event, Lock
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

from smoke_account_usage import project_fixture_database
from smoke_artifact_downloads import verify as verify_downloads
from smoke_cell_faults import eventually, serve
from smoke_compatible_audio import AudioProvider, TRANSCRIBED_TEXT, WAV
from smoke_connector_recovery import wait_for_status
from smoke_input_asset_inventory import verify as verify_inputs
from smoke_media_finishing import verify_media as verify_workflow
from smoke_plugin_inference import config
from smoke_workflow_contract import HOST, call, loopback_port, ready, rehearse, service, setup_api


REPLAY_PAYLOAD = b"StorageCraft committed upload replay fixture."


class StorageFaults(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def relay(self):
        key = self.path.rsplit("/", 1)[-1]
        gateway_asset = key != "0" * 32  # The readiness marker is outside the fault scenarios.
        server = self.server
        if self.command == "GET" and self.path == server.unverified:
            return self.send_error(503)
        if self.command == "DELETE" and gateway_asset:
            with server.delete_lock:
                first = server.blocked_key is None
                if first:
                    server.blocked_key = key
                    server.delete_started.set()
            if first:
                server.release_delete.wait(12)
                # Leave the first object intact when the gateway drops the request during shutdown.
                try:
                    self.send_error(503)
                except (BrokenPipeError, ConnectionResetError):
                    pass
                return

        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        headers = {name: self.headers[name] for name in ("Authorization", "Content-Type") if name in self.headers}
        connection = HTTPConnection(HOST, server.upstream_port, timeout=3)
        try:
            connection.request(self.command, self.path, body if self.command == "PUT" else None, headers)
            response = connection.getresponse()
            data = response.read()
            if self.command == "PUT" and gateway_asset and response.status == 204:
                fault = server.put_fault
                server.put_fault = None
                if fault == "disconnect":
                    server.disconnected = self.path
                    self.connection.shutdown(socket.SHUT_RDWR)
                    self.close_connection = True
                    return
                if fault == "verify":
                    server.unverified = self.path
            self.send_response(response.status)
            self.send_header("Content-Length", str(len(data)))
            if response.getheader("Content-Type"):
                self.send_header("Content-Type", response.getheader("Content-Type"))
            self.end_headers()
            if data:
                self.wfile.write(data)
        finally:
            connection.close()

    do_GET = do_PUT = do_DELETE = relay


def upload_fixture(port, session, account, project, body, status=201, **headers):
    path = "/v1/assets?" + urlencode({"account_id": account, "project_id": project})
    return call(port, path, status, method="POST", body=body, headers={
        **session, "Content-Type": "text/plain", "X-TokenCraft-Content-Sha256": sha256(body).hexdigest(), **headers,
    })[0]


def verify_storage_outage(gateway, directory, settings, sql, session, account, project, original=None):
    probe = {"Authorization": f"Bearer {settings['TOKENCRAFT_CAPACITY_TOKEN']}"}
    body = b"StorageCraft outage fixture."
    digest = sha256(body).hexdigest()
    with setup_api(gateway, directory, settings) as (port, _):
        def storage_unavailable():
            capacity, _ = call(port, "/internal/capacity", 200, headers=probe)
            return capacity["checks"]["artifact_storage"] == "unavailable"

        eventually(storage_unavailable, "capacity to report the storage outage")
        public, headers = call(port, "/ready", 200)
        directives = {item.strip() for value in headers.get_all("Cache-Control", []) for item in value.split(",")}
        assert public == {"ready": True} and "no-store" in directives, (public, headers)
        if original is not None:
            reserved = sql("SELECT count(*) FROM gateway_managed_files")
            assert upload_fixture(port, session, account, project, REPLAY_PAYLOAD) == original
            assert sql("SELECT count(*) FROM gateway_managed_files") == reserved
            upload_fixture(port, session, account, project, b"Incorrect bytes", 400,
                           **{"X-TokenCraft-Content-Sha256": original["sha256"]})
            foreign, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}", 201,
                              method="POST", headers=session, body={
                                  "name": "Outside the uploaded client scope", "client_ref": "other-client",
                                  "scopes": ["requests:submit"],
                              })
            upload_fixture(port, {"Authorization": f"Bearer {foreign['token']}"}, account, project, REPLAY_PAYLOAD, 503)
            print("PASS a verified upload replay recovered its original receipt without StorageCraft or another reservation")
        error = upload_fixture(port, session, account, project, body, 503)
        assert error["error"]["code"] == "service_unavailable"
    assert sql(
        "SELECT count(*) FROM gateway_assets WHERE project_id = :'project' AND sha256 = :'digest'",
        project=project, digest=digest,
    ) == "0"
    print("PASS a storage outage preserved public API readiness, raised a private capacity signal, and rejected the upload")


def verify_expiry(gateway, directory, settings, sql, origin, secret, project):
    key = sql(
        "SELECT managed_key FROM gateway_assets WHERE project_id = :'project' AND retained_at IS NULL "
        "AND retired_at IS NULL AND expires_at > now() AND managed_key IS NOT NULL ORDER BY id LIMIT 1",
        project=project,
    )
    namespace = sql("SELECT coalesce(legacy_storage_prefix::text, id) FROM gateway_artifact_namespace WHERE singleton")
    url = f"{origin}/internal/v1/tokencraft-assets/{sha256(namespace.encode()).hexdigest()}/{key}"
    request = Request(url, headers={"Authorization": f"Bearer {secret}"})
    with urlopen(request, timeout=2) as response:
        assert response.status == 200
    sql("UPDATE gateway_assets SET expires_at = now() - interval '1 second' WHERE managed_key = :'key'", key=key)

    def removed():
        if sql("SELECT count(*) FROM gateway_managed_files WHERE object_key = :'key'", key=key) != "0":
            return False
        try:
            with urlopen(request, timeout=2):
                return False
        except HTTPError as error:
            return error.code == 404

    worker_port = loopback_port()
    worker = dict(settings, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port))
    with service("managed-cleanup", [gateway], directory, worker, lambda: ready(worker_port)):
        eventually(removed, "the expired asset was deleted from StorageCraft", timeout=12)
    print("PASS expiry released the managed reference and deleted the remote object")


def verify_interrupted_storage(gateway, directory, settings, sql, session, account, project, storage_port):
    with serve(ThreadingHTTPServer((HOST, 0), StorageFaults)) as proxy:
        proxy.upstream_port = storage_port
        proxy.put_fault = "disconnect"
        proxy.disconnected = proxy.unverified = proxy.blocked_key = None
        proxy.delete_lock = Lock()
        proxy.delete_started, proxy.release_delete = Event(), Event()
        settings = dict(settings, TOKENCRAFT_MANAGED_STORAGE_ORIGIN=f"http://{HOST}:{proxy.server_port}")
        with setup_api(gateway, directory, settings) as (port, _):
            receipt = upload_fixture(port, session, account, project, b"Recover after StorageCraft commits a PUT.")
            saved_key = sql("SELECT managed_key FROM gateway_assets WHERE id = :'id'", id=receipt["id"])
            assert proxy.disconnected and proxy.disconnected.endswith("/" + saved_key)

            proxy.put_fault = "verify"
            body = b"Stage a StorageCraft file that fails verification."
            error = upload_fixture(port, session, account, project, body, 503)
            assert error["error"]["code"] == "service_unavailable" and proxy.unverified
            orphan = proxy.unverified.rsplit("/", 1)[-1]
            assert sql("SELECT count(*) FROM gateway_assets WHERE managed_key = :'key'", key=orphan) == "0"
            assert sql("SELECT count(*) FROM gateway_managed_files WHERE object_key = :'key' AND cleanup_at > now()",
                       key=orphan) == "1"
        print("PASS a lost StorageCraft response recovered after verification, and a failed verification published no reference")

        def object_status(key):
            namespace = proxy.unverified.rsplit("/", 1)[0]
            request = Request(f"http://{HOST}:{storage_port}{namespace}/{key}", headers={
                "Authorization": f"Bearer {settings['TOKENCRAFT_MANAGED_STORAGE_SECRET']}",
            })
            try:
                with urlopen(request, timeout=2) as response:
                    return response.status
            except HTTPError as error:
                with error:
                    return error.code

        assert object_status(saved_key) == object_status(orphan) == 200
        sql("DELETE FROM gateway_assets WHERE id = :'id'", id=receipt["id"])
        sql("UPDATE gateway_managed_files SET cleanup_at = now() WHERE object_key = :'key'", key=orphan)

        def removed(key):
            return (object_status(key) == 404
                    and sql("SELECT count(*) FROM gateway_managed_files WHERE object_key = :'key'", key=key) == "0")

        worker_port = loopback_port()
        worker = dict(settings, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port))
        try:
            with service("managed-interrupted-cleanup", [gateway], directory, worker, lambda: ready(worker_port)):
                assert proxy.delete_started.wait(6), "No StorageCraft cleanup started"
                assert proxy.blocked_key in {saved_key, orphan}
                remaining = orphan if proxy.blocked_key == saved_key else saved_key
                eventually(lambda: removed(remaining), "independent cleanup while the first StorageCraft deletion stalls", timeout=5)
                assert object_status(proxy.blocked_key) == 200
        finally:
            proxy.release_delete.set()

        assert sql("SELECT deleting AND cleanup_at > now() FROM gateway_managed_files WHERE object_key = :'key'",
                   key=proxy.blocked_key) == "t"
        sql("UPDATE gateway_managed_files SET cleanup_at = now() WHERE object_key = :'key'", key=proxy.blocked_key)
        with service("managed-cleanup-replacement", [gateway], directory, worker, lambda: ready(worker_port)):
            eventually(lambda: removed(proxy.blocked_key), "the replacement worker to retry the expired deletion lease", timeout=6)
    print("PASS independent cleanup during a stalled StorageCraft deletion and lease recovery after worker restart")


def verify_rollback(gateway, directory, settings, sql, session, account, project):
    fallback = b"Legacy write after rollback."

    def upload(port, data, media_type):
        receipt, _ = call(port, "/v1/assets", 201, method="POST", body=data, headers={
            **auth, "Content-Type": media_type, "X-TokenCraft-Content-Sha256": sha256(data).hexdigest(),
        })
        return receipt

    with setup_api(gateway, directory, settings) as (port, _):
        grant, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}", 201,
                        method="POST", headers=session, body={
                            "name": "StorageCraft write rollback", "client_ref": "storagecraft-rollback",
                            "scopes": ["requests:submit", "requests:read"],
                        })
        auth = {"Authorization": f"Bearer {grant['token']}"}
        original = upload(port, WAV, "audio/wav")

    with serve(ThreadingHTTPServer((HOST, 0), AudioProvider)) as provider:
        provider.jobs = {}
        fixture = directory / "managed-rollback-provider"
        fixture.mkdir()
        rollback = config(fixture, provider.server_port, dict(settings, TOKENCRAFT_MANAGED_STORAGE_WRITES="0"))
        worker_port = loopback_port()
        worker = dict(rollback, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port))
        with (
            setup_api(gateway, directory, rollback) as (port, _),
            service("managed-rollback-worker", [gateway], directory, worker, lambda: ready(worker_port)),
        ):
            assert upload(port, WAV, "audio/wav") == original
            legacy = upload(port, fallback, "text/plain")
            accepted, _ = call(port, "/v1/inference", 202, method="POST", headers={
                **auth, "Idempotency-Key": "storagecraft-read-after-write-rollback",
            }, body={"model": "transcription", "input": {
                "type": "transcription", "language": "en", "byte_length": len(WAV),
                "audio": {"type": "upload", "id": original["id"]},
            }})
            wait_for_status(port, accepted, auth, "succeeded", timeout=12)
            result, _ = call(port, accepted["status_url"] + "/result", 200, headers=auth)
            assert result["result"]["inference"] == {"type": "transcription", "text": TRANSCRIBED_TEXT}
            assert set(provider.jobs) == {accepted["id"]}
    assert sql(
        "SELECT payload IS NULL AND managed_key IS NOT NULL FROM gateway_assets WHERE id = :'id'",
        id=original["id"],
    ) == "t"
    assert sql(
        "SELECT payload IS NOT NULL AND managed_key IS NULL FROM gateway_assets WHERE id = :'id'",
        id=legacy["id"],
    ) == "t"
    print("PASS write rollback preserved the managed receipt, delivered its exact WAV bytes to a fixture connector, "
          "and wrote the next asset inline")


def verify(gateway, directory, settings, session, account, project, *, owner, storage, case):
    port = loopback_port()
    origin = f"http://{HOST}:{port}"
    secret = token_urlsafe(32)
    storage_env = {
        "PATH": settings["PATH"],
        "STORAGE_MODE": "demo",
        "STORAGE_ORIGIN": origin,
        "STORAGE_DATA_DIR": str(directory / "storage-craft"),
        "STORAGE_TOKENCRAFT_MANAGED_SECRET": secret,
        "PORT": str(port),
    }

    def storage_ready():
        with urlopen(origin + "/readyz", timeout=2) as response:
            return response.status == 200

    settings = dict(
        settings,
        TOKENCRAFT_MANAGED_STORAGE_ORIGIN=origin,
        TOKENCRAFT_MANAGED_STORAGE_SECRET=secret,
    )
    sql, _, _ = project_fixture_database(directory, owner)
    if case == "inputs":
        verify_storage_outage(gateway, directory, settings, sql, session, account, project)
    with service("storage-craft", ["node", storage / "src/main.mjs"], directory, storage_env, storage_ready):
        if case == "inputs":
            verify_inputs(gateway, directory, settings, session, account, project, owner=owner)
            expected = sql(
                "SELECT count(*) > 0 AND bool_and(payload IS NULL AND managed_key IS NOT NULL) "
                "FROM gateway_assets WHERE project_id = :'project'", project=project,
            )
        elif case == "downloads":
            verify_downloads(gateway, directory, settings, session, account, project)
            expected = sql(
                "SELECT count(*) > 0 AND bool_and(objects.target LIKE 'sc_%' AND artifact.payload IS NULL) "
                "FROM gateway_artifacts artifact JOIN gateway_requests request ON request.id = artifact.request_id "
                "LEFT JOIN gateway_artifact_objects objects ON objects.object_key = artifact.bucket_key "
                "WHERE request.project_id = :'project' AND artifact.archive_sha256 IS NULL", project=project,
            )
        else:
            verify_workflow(gateway, directory, settings, session, account, project)
            expected = sql(
                "SELECT count(*) > 0 AND bool_and(artifact.ciphertext IS NULL AND artifact.managed_key IS NOT NULL) "
                "FROM workflow_tool_artifacts artifact JOIN workflow_runs run ON run.id = artifact.run_id "
                "WHERE run.project_id = :'project'", project=project,
            )
        assert expected == "t", f"{case} did not publish StorageCraft references"
        if case == "inputs":
            verify_expiry(gateway, directory, settings, sql, origin, secret, project)
            verify_rollback(gateway, directory, settings, sql, session, account, project)
            verify_interrupted_storage(gateway, directory, settings, sql, session, account, project, port)
            with setup_api(gateway, directory, settings) as (api, _):
                original = upload_fixture(api, session, account, project, REPLAY_PAYLOAD)
                reserved = sql("SELECT count(*) FROM gateway_managed_files")
                assert upload_fixture(api, session, account, project, REPLAY_PAYLOAD) == original
                assert sql("SELECT count(*) FROM gateway_managed_files") == reserved
    if case == "inputs":
        verify_storage_outage(gateway, directory, settings, sql, session, account, project, original)
    print(f"PASS {case} used StorageCraft for file bytes")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    parser.add_argument("storage", type=Path)
    parser.add_argument("--case", choices=("inputs", "downloads", "workflow"), required=True)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-managed-assets-") as directory:
        rehearse(
            args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(directory),
            verification=partial(verify, storage=args.storage.resolve(strict=True), case=args.case), with_owner=True,
        )


if __name__ == "__main__":
    main()
