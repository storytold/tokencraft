"""Verify production with commerce off and with Stripe infrastructure staged."""

import argparse
from base64 import urlsafe_b64encode
from contextlib import ExitStack, contextmanager
from datetime import datetime, timedelta, timezone
from functools import partial
from hashlib import sha256
import hmac
from http.client import HTTPSConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
from secrets import token_hex
import signal
import ssl
import subprocess
from tempfile import TemporaryDirectory
from threading import Thread
from time import monotonic, sleep, time
from urllib.parse import parse_qs, urlencode, urlsplit

from billing_ingress import check_browser, ingress
from postgres_tools import create_tls_files, postgres_bin
from smoke_workflow_contract import ComputeFixture, FIXTURES, HOST, ROOT, command, compute_profile, loopback_port, ready, service


@contextmanager
def craft_auth_fixture(origin, certificate, key):
    """A loopback Craft Auth fixture with synthetic identities, state and cookies."""
    def handle(value):
        return urlsafe_b64encode(bytes([value]) * 32).decode().rstrip("=")

    issuer = "https://identity.example.test/realms/fixture"
    principal = "5150ae61-c4f9-4d12-a092-000000000001"
    operation = "4699eabc-908e-4cb7-bb20-000000000001"
    linked_user = None

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            nonlocal linked_user
            if self.headers.get("Authorization") != f"Bearer {handle(1)}":
                self.send_error(401)
                return
            data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            path = self.path.removeprefix("/v1/products/tokencraft/")
            if path == "browser/options":
                result = {"enterpriseSso": False}
            elif path == "browser/start":
                assert data == {"intent": "sign-in", "reauthenticate": False}
                query = urlencode({"state": handle(2), "redirect_uri": origin + "/v1/auth/craft/callback",
                                   "response_type": "code", "code_challenge_method": "S256",
                                   "code_challenge": handle(7), "nonce": handle(8)})
                result = {"authorizationUrl": f"{issuer}/protocol/openid-connect/auth?{query}",
                          "browserBinding": handle(3), "expiresIn": 900}
            elif path == "browser/finish":
                assert data == {"state": handle(2), "code": "synthetic-code", "browserBinding": handle(3)}
                result = {"signIn": handle(4), "linked": False, "provisioning": {
                    "principalId": principal, "verifiedEmail": "commerce-off@example.test",
                    "keycloakSubject": principal,
                }}
            elif path == "provisioning/begin":
                assert data == {"signIn": handle(4)}
                result = {"operationId": operation}
            elif path == "provisioning/complete":
                assert data["signIn"] == handle(4) and data["operationId"] == operation
                linked_user = data["localAccountId"]
                result = {"localAccountId": linked_user}
            elif path == "sessions/issue":
                assert data == {"signIn": handle(4)} and linked_user
                result = {"session": handle(5), "localAccountId": linked_user,
                          "expiresAt": (datetime.now(timezone.utc) + timedelta(hours=1)).isoformat()}
            elif path == "sessions/check":
                assert data == {"session": handle(5)} and linked_user
                result = {"localAccountId": linked_user}
            else:
                self.send_error(404)
                return
            payload = json.dumps(result).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    with ThreadingHTTPServer((HOST, 0), Handler) as server:
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.minimum_version = ssl.TLSVersion.TLSv1_2
        tls.load_cert_chain(certificate, key)
        server.socket = tls.wrap_socket(server.socket, server_side=True)
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield {
                "TOKENCRAFT_CRAFT_IDENTITY_ORIGIN": f"https://localhost:{server.server_port}",
                "TOKENCRAFT_CRAFT_IDENTITY_ISSUER": issuer,
                "TOKENCRAFT_CRAFT_IDENTITY_SECRET": handle(1),
            }
        finally:
            server.shutdown()
            thread.join()


def fixture_cookie(headers, name):
    return next(value for value in headers.get_all("Set-Cookie", []) if value.startswith(name + "="))


def craft_auth_session(call, fixture_secret):
    credentials = {"email": "legacy-denied@example.test", "password": token_hex(24)}
    call("/v1/auth/signup", 403, method="POST", body=credentials)
    assert not call("/v1/auth/craft", 200)[0]["legacy_sign_in"]
    started, headers = call("/v1/auth/craft/start", 200, method="POST", body={"action": "sign_in"})
    state = parse_qs(urlsplit(started["authorization_url"]).query)["state"][0]
    cookie_key = hmac.new(fixture_secret.encode(), b"tokencraft/craft-identity/browser-cookie/v1", sha256).digest()
    browser_name = "__Host-tokencraft-shared-browser-v2-" + hmac.new(cookie_key, state.encode(), sha256).hexdigest()[:24]
    browser = fixture_cookie(headers, browser_name).split(";", 1)[0]
    _, callback = call("/v1/auth/craft/callback?" + urlencode({"code": "synthetic-code", "state": state}),
                       303, headers={"Cookie": browser})
    provision = fixture_cookie(callback, "__Host-tokencraft-shared-provision").split(";", 1)[0]
    attempt = parse_qs(urlsplit(callback["Location"]).query)["attempt"][0]
    _, signed = call("/v1/auth/craft/provision", 200, method="POST", body={"attempt": attempt, "confirmed": True},
                     headers={"Cookie": provision})
    cookie = fixture_cookie(signed, "__Host-tokencraft-shared")
    assert "; Secure" in cookie and "; HttpOnly" in cookie
    return {"Cookie": cookie.split(";", 1)[0]}


def verify_stripe_staging(call, session, scope, signing_key):
    assert call("/v1/commerce", 200)[0] == {"managed_credits": True, "checkout": True}
    assert call("/v1/consumer-credits" + scope, 200, headers=session)[0]["available_usd_nanos"] == "0"
    call("/v1/billing/topups" + scope, 401)
    history, _ = call("/v1/billing/topups" + scope, 200, headers=session)
    assert history["amounts_cents"] == [] and history["topups"] == []
    assert [provider["id"] for provider in history["processors"]] == ["stripe_live"]
    call("/v1/billing/topups" + scope, 409, method="POST",
         headers={**session, "Idempotency-Key": "paused-stripe-fixture"},
         body={"processor": "stripe_live", "amount_cents": 1000})

    webhook = "/v1/billing/webhooks/stripe"
    call(webhook, 401, method="POST", body={}, send_origin=False)
    event = {
        "id": "evt_fixture", "livemode": True, "account": "acct_fixture",
        "type": "checkout.session.completed",
        "data": {"object": {"id": "cs_live_fixture", "payment_status": "unpaid"}},
    }

    def signed_headers():
        timestamp = int(time())
        body = f"{timestamp}." + json.dumps(event)
        signature = hmac.new(signing_key.encode(), body.encode(), "sha256").hexdigest()
        return {"Stripe-Signature": f"t={timestamp},v1={signature}"}

    call(webhook, 204, method="POST", body=event, headers=signed_headers(), send_origin=False)
    event["livemode"] = False
    call(webhook, 401, method="POST", body=event, headers=signed_headers(), send_origin=False)
    print("PASS staged Stripe authenticated billing reads, paused purchases and signed raw webhooks")


class KeyedProvider(ComputeFixture):
    def do_POST(self):
        if self.headers.get("Authorization") != f"Bearer {self.server.fixture_key}":
            return self.json_reply(401, {"error": "missing configured provider key"})
        super().do_POST()


def verify(gateway, admin, folder, console):
    path = {"PATH": os.environ["PATH"], "LANG": "C"}
    pg = postgres_bin()
    data = folder / "pg"
    owner_password, runtime_password = token_hex(24), token_hex(24)
    command(pg / "initdb", "-D", data, "--no-locale", "--encoding=UTF8", "--wal-segsize=1",
            "--auth=scram-sha-256", "--username=tokencraft", "--pwfile=/dev/stdin",
            cwd=folder, env=path, stdin=owner_password + "\n")
    ca, server_key, certificate = create_tls_files(folder, lambda *args: command(*args, cwd=folder, env=path))
    server_key.chmod(0o600)
    db_port, gateway_port = loopback_port(), loopback_port()
    ssl_query = urlencode({"sslmode": "verify-full", "sslrootcert": ca})

    def url(login, password):
        return f"postgresql://{login}:{password}@localhost:{db_port}/postgres?{ssl_query}"

    postgres_env = dict(path, PGHOST="localhost", PGPORT=str(db_port), PGUSER="tokencraft",
                        PGPASSWORD=owner_password, PGSSLMODE="verify-full", PGSSLROOTCERT=str(ca))
    psql = (pg / "psql", "-XAtw", "-d", "postgres", "-v", "ON_ERROR_STOP=1")

    def db_ready():
        return subprocess.run([pg / "pg_isready", "-qt", "1", "-d", "postgres"],
                              env=postgres_env, timeout=3, check=False).returncode == 0

    with ExitStack() as stack:
        stack.enter_context(service("postgres-tls", [pg / "postgres", "-D", data, "-h", HOST, "-p", str(db_port),
            "-c", "unix_socket_directories=", "-c", "ssl=on", "-c", f"ssl_cert_file={certificate}",
            "-c", f"ssl_key_file={server_key}"], folder, path, db_ready, shutdown=signal.SIGINT))
        command(admin, "migrate", cwd=folder, env=dict(path, FOUNDATION_ENV="production",
                DATABASE_URL=url("tokencraft", owner_password)))
        command(*psql, "-v", "runtime_role=tokencraft_runtime", "-f", FIXTURES / "create-runtime-role.sql",
                "-f", ROOT / "deploy/postgres/grant-runtime.sql", cwd=folder,
                env=dict(postgres_env, TOKENCRAFT_RUNTIME_APP_PASSWORD=runtime_password))
        profile, servers = stack.enter_context(compute_profile(folder))
        catalog_path, bindings_path = Path(profile["catalog"]), Path(profile["bindings"])
        catalog, bindings = json.loads(catalog_path.read_text()), json.loads(bindings_path.read_text())
        catalog["offers"] = [offer for offer in catalog["offers"] if offer["id"] in ("fixture-chat", "fixture-partner")]
        for offer in catalog["offers"]:
            offer["pricing"]["usd_nanos_per_1000_input_tokens"] = 1_000_000
        catalog_path.write_text(json.dumps(catalog))
        target = next(binding["targets"][0] for binding in bindings["bindings"] if binding["name"] == "fixture-partner")
        target["key_env"] = "TOKENCRAFT_LOCAL_CHAT_KEY_PARTNER"
        bindings_path.write_text(json.dumps(bindings))
        servers["partner"].RequestHandlerClass = KeyedProvider
        servers["partner"].fixture_key = token_hex(24)
        origin = stack.enter_context(ingress(gateway_port, console or folder, tls=(certificate, server_key)))
        identity = stack.enter_context(craft_auth_fixture(origin, certificate, server_key))
        env = dict(path, FOUNDATION_ENV="production", COOKIE_SECURE="true", APP_BASE_URL=origin,
                   TOKENCRAFT_CRAFT_IDENTITY_CA_FILE=str(ca), **identity,
                   DATABASE_URL=url("tokencraft_runtime", runtime_password), API_GATEWAY_PORT=str(gateway_port),
                   TOKENCRAFT_CORE_CATALOG=str(catalog_path), TOKENCRAFT_LOCAL_CHAT_BINDINGS=str(bindings_path),
                   TOKENCRAFT_LOCAL_CHAT_KEY_PARTNER=servers["partner"].fixture_key, SESSION_SECRET=token_hex(32),
                   TOKENCRAFT_DEMO_PAYLOAD_KEY=token_hex(32))
        stack.enter_context(service("production-commerce-off", [gateway], folder, env, lambda: ready(gateway_port)))
        tls = ssl.create_default_context(cafile=str(ca))

        def call(pathname, expected, *, method="GET", body=None, headers=None, target=origin, send_origin=True):
            connection = HTTPSConnection("localhost", urlsplit(target).port, context=tls, timeout=15)
            values = dict(headers or {})
            if send_origin:
                values["Origin"] = target
            if body is not None:
                values["Content-Type"] = "application/json"
            try:
                connection.request(method, pathname, None if body is None else json.dumps(body), values)
                response = connection.getresponse()
                data = response.read()
                payload = json.loads(data) if response.headers.get_content_type() == "application/json" else data
                assert response.status in (expected if isinstance(expected, tuple) else (expected,)), (
                    method, pathname, response.status, payload,
                )
                return payload, response.headers
            finally:
                connection.close()

        assert call("/v1/commerce", 200)[0] == {"managed_credits": False, "checkout": False}
        session = craft_auth_session(call, env["SESSION_SECRET"])
        account = call("/v1/accounts", 200, headers=session)[0]["accounts"][0]["account_id"]
        scope = f"?account_id={account}"
        project = next(row["id"] for row in call("/v1/projects" + scope, 200, headers=session)[0] if row["is_default"])
        capabilities, _ = call(f"/v1/workflows/capabilities{scope}&project_id={project}", 200, headers=session)
        assert capabilities["logic_steps"]
        workflows = f"/v1/projects/{project}/workflows"
        draft, _ = call(workflows + scope, 201, method="POST", headers=session, body={
            "schema": 1, "title": "Hosted draft", "inputs": {}, "nodes": [], "outputs": {}, "max_usd_nanos": 0,
        })
        saved, _ = call(f"{workflows}/{draft['id']}{scope}", 200, headers=session)
        assert saved["draft"] == draft["draft"]
        print("PASS production workflow draft creation uses the gateway payload key")
        principal, _ = call(f"/v1/projects/{project}/service-principals" + scope, 201, method="POST", headers=session,
                            body={"name": "Commerce-free project", "scopes": [
                                "requests:submit", "requests:read", "usage:read", "exports:read",
                            ], "client_ref": "compute-fixture"})
        credential = {"Authorization": "Bearer " + principal["token"]}
        request_ids = []
        for model, expected in (("fixture-chat", "standby"), ("fixture-partner", "partner")):
            response, headers = call("/v1/chat/completions", 200, method="POST", headers=credential,
                                     body={"model": model, "messages": [{"role": "user", "content": "Self-hosted fixture"}],
                                           "max_tokens": 8})
            assert response["choices"][0]["message"]["content"] == expected
            request_ids.append(headers["TokenCraft-Request-Id"])
        assert servers["partner"].requests == 1
        usage = call("/v1/usage", 200, headers=credential)[0]
        assert usage["totals"]["requests"] == 2 and usage["client_ref"] == "compute-fixture"
        deadline = monotonic() + 8
        while True:
            exported, _ = call("/v1/exports/events", 200, headers=credential)
            if all(any(request.encode() in line and b"request.succeeded" in line for line in exported.splitlines())
                   for request in request_ids):
                break
            assert monotonic() < deadline, "missing scoped successful request exports"
            sleep(0.1)
        call("/v1/routing-policy" + scope + f"&project_id={project}", 200, method="PUT", headers=session,
             body={"expected_revision": 0, "policy": {"monthly_estimated_budget_usd_nanos": 1}})
        denied, _ = call("/v1/chat/completions", (402, 409, 429), method="POST", headers=credential,
                         body={"model": "fixture-partner", "messages": [{"role": "user", "content": "Over budget"}]})
        assert denied["error"]["code"] == "monthly_budget_exceeded" and servers["partner"].requests == 1
        call("/v1/consumer-image/quote" + scope, (404, 409), method="POST", headers=session,
             body={"input": {"model": "fixture-chat", "workload": {"kind": "image", "count": 1, "aspect_ratio": "1:1"}},
                   "funding": {"provider": "openrouter", "mode": "managed_credits"}})
        call("/v1/billing/topups" + scope, 404, headers=session)
        call("/v1/consumer-credits" + scope, 404, headers=session)
        for processor in ("stripe", "square", "paypal"):
            call(f"/v1/billing/webhooks/{processor}", 404, method="POST", body={})
        assert command(*psql, "-c", """SELECT (SELECT count(*) FROM gateway_credit_postings),
            (SELECT count(*) FROM gateway_credit_holds), (SELECT count(*) FROM gateway_checkout_topups)""",
                       cwd=folder, env=postgres_env) == "0|0|0"
        print("PASS production HTTPS and PostgreSQL TLS, operator key and compute, budgets, scoped exports and zero checkout or wallet activity")
        if console:
            check_browser(origin, "off", cookie=session["Cookie"])

        checkout_password = token_hex(24)
        command(*psql, "-c", f"CREATE ROLE tokencraft_checkout LOGIN PASSWORD '{checkout_password}'",
                "-v", "checkout_role=tokencraft_checkout", "-f", ROOT / "deploy/postgres/grant-checkout.sql",
                cwd=folder, env=postgres_env)
        stripe_port = loopback_port()
        stripe_origin = stack.enter_context(ingress(stripe_port, console or folder, tls=(certificate, server_key)))
        signing_key = "whsec_" + token_hex(24)
        stripe_env = dict(env, API_GATEWAY_PORT=str(stripe_port), APP_BASE_URL=stripe_origin,
                          TOKENCRAFT_ENABLE_MANAGED_CREDITS="true", TOKENCRAFT_PAUSE_NEW_CHECKOUTS="true",
                          TOKENCRAFT_CHECKOUT_PROCESSOR="stripe_live",
                          TOKENCRAFT_CHECKOUT_DATABASE_URL=url("tokencraft_checkout", checkout_password),
                          TOKENCRAFT_STRIPE_LIVE_KEY="rk_live_fixture", TOKENCRAFT_STRIPE_ACCOUNT_ID="acct_fixture",
                          TOKENCRAFT_STRIPE_WEBHOOK_SECRET=signing_key)
        stack.enter_context(service("production-stripe-paused", [gateway], folder, stripe_env, lambda: ready(stripe_port)))
        verify_stripe_staging(partial(call, target=stripe_origin), session, scope, signing_key)
        if console:
            check_browser(stripe_origin, "stripe-paused", cookie=session["Cookie"])
        unpaused = subprocess.run([gateway], cwd=folder, env=dict(stripe_env,
            API_GATEWAY_PORT=str(loopback_port()), TOKENCRAFT_PAUSE_NEW_CHECKOUTS="false"),
            capture_output=True, text=True, timeout=15)
        assert unpaused.returncode != 0 and "requires new checkouts to be paused" in unpaused.stderr
        assert command(*psql, "-c", """SELECT (SELECT count(*) FROM gateway_credit_postings),
            (SELECT count(*) FROM gateway_checkout_topups), (SELECT count(*) FROM gateway_checkout_events)""",
                       cwd=folder, env=postgres_env) == "0|0|0"
        captured = command(*psql, "-q", "-v", f"fixture_account={account}", cwd=folder, env=postgres_env, stdin="""
            BEGIN;
            SET LOCAL ROLE tokencraft_checkout;
            INSERT INTO gateway_checkout_topups (id, account_id, intent_key, processor, merchant, amount_cents)
                VALUES (repeat('a', 32), :'fixture_account', 'production-fixture', 'stripe_live', 'acct_fixture', 1000);
            UPDATE gateway_checkout_topups
                SET order_id = 'cs_live_fixture', checkout_url = 'https://checkout.stripe.com/c/pay/cs_live_fixture'
                WHERE id = repeat('a', 32);
            SELECT gateway_checkout_capture(
                repeat('a', 32), 'stripe_live', 'acct_fixture', 'cs_live_fixture', 'pi_fixture', 1000
            );
            SELECT gateway_checkout_capture(
                repeat('a', 32), 'stripe_live', 'acct_fixture', 'cs_live_fixture', 'pi_fixture', 1000
            );
            RESET ROLE;
            SELECT count(*), sum(amount_usd_nanos), EXISTS (SELECT 1 FROM gateway_checkout_test_funding)
                FROM gateway_credit_postings;
            ROLLBACK;
        """)
        assert captured.splitlines() == ["t", "f", "1|10000000000|f"]
        print("PASS restricted Stripe settlement posts once and keeps the production journal separate from tests")

        command(*psql, "-c", "INSERT INTO gateway_checkout_test_funding VALUES (true)", cwd=folder, env=postgres_env)
        refused = subprocess.run([gateway], cwd=folder, env=dict(env, API_GATEWAY_PORT=str(loopback_port())),
                                 capture_output=True, text=True, timeout=15)
        assert refused.returncode != 0 and "cannot serve real managed inference" in refused.stderr
        print("PASS production startup refused a database carrying test checkout funds")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    parser.add_argument("--console", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-production-commerce-off-") as folder:
        verify(args.gateway.resolve(strict=True), args.admin.resolve(strict=True),
               Path(folder), args.console.resolve(strict=True) if args.console else None)


if __name__ == "__main__":
    main()
