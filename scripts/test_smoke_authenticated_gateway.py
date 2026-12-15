"""Verify the release smoke check withholds the project key until readiness passes."""

from contextlib import redirect_stderr, redirect_stdout
from hashlib import sha256
from http.client import HTTPMessage
from io import StringIO
import os
import sys
import unittest
from unittest.mock import Mock, call, patch

import smoke_authenticated_gateway as smoke


REVISION = "a" * 40


def readiness(*, revision=REVISION, cache_control="no-store", age=None):
    headers = HTTPMessage()
    headers["TokenCraft-Source-Revision"] = revision
    if cache_control is not None:
        headers["Cache-Control"] = cache_control
    if age is not None:
        headers["Age"] = age
    return {"ready": True}, headers


class RevisionPreflightTest(unittest.TestCase):
    def test_fal_pilot_requires_a_revision_before_using_a_key(self):
        args = ["smoke_authenticated_gateway.py", "--api", "https://api.example.test", "--fal-pilot"]
        with (patch.object(sys, "argv", args), patch.object(smoke, "Gateway") as gateway,
              redirect_stderr(StringIO()) as stderr):
            with self.assertRaises(SystemExit) as failure:
                smoke.main()
            self.assertEqual(failure.exception.code, 2)
            self.assertIn("requires HTTPS origins and an expected gateway --revision", stderr.getvalue())
            gateway.assert_not_called()

    def test_an_unverified_peer_stops_the_check_before_a_key_is_used(self):
        peers = (readiness(revision="b" * 40), readiness(age="19"), readiness(cache_control=None))
        args = ["smoke_authenticated_gateway.py", "--api", "https://api.example.test",
                "--peer", "https://console.example.test", "--revision", REVISION, "--request-id", "req_Fixture"]
        with (
            patch.object(sys, "argv", args),
            patch.dict(os.environ, TOKENCRAFT_SMOKE_API_KEY="synthetic-fixture-token"),
            patch.object(smoke.ssl, "create_default_context"),
            patch.object(smoke, "Gateway") as gateway,
            patch.object(smoke, "verify_saved_receipt") as verify_receipt,
            redirect_stderr(StringIO()),
        ):
            for peer in peers:
                with self.subTest(headers=peer[1].items()):
                    gateway.reset_mock()
                    gateway.return_value.json.side_effect = [readiness(), peer]
                    with self.assertRaises(SystemExit) as failure:
                        smoke.main()
                    self.assertEqual(failure.exception.code, 1)
                    self.assertEqual([call.args[1] for call in gateway.call_args_list], [None, None])
                    verify_receipt.assert_not_called()

    def test_a_fresh_revision_can_be_served_without_an_age_or_at_age_zero(self):
        with patch.object(smoke, "Gateway") as gateway:
            gateway.return_value.json.side_effect = [readiness(), readiness(age="0")]
            address = smoke.origin("https://api.example.test")
            smoke.verify_revision(address, None, REVISION)
            smoke.verify_revision(address, None, REVISION)
            self.assertEqual([call.args[1] for call in gateway.call_args_list], [None, None])


class ScopedResponseFreshnessTest(unittest.TestCase):
    def test_versioned_check_rejects_mismatched_and_ambiguous_gateway_responses(self):
        gateway = smoke.Gateway(smoke.origin("http://localhost:4000"), "synthetic-fixture-token", None,
                                private_api=True, revision=REVISION)
        for status in (200, 401):
            for revisions in ((), ("b" * 40,), (REVISION, REVISION)):
                with self.subTest(status=status, revisions=revisions):
                    headers = HTTPMessage()
                    headers["Cache-Control"] = "private, no-store"
                    for revision in revisions:
                        headers["TokenCraft-Source-Revision"] = revision
                    response = Mock(status=status, headers=headers)
                    with patch.object(smoke, "HTTPConnection") as connection:
                        connection.return_value.getresponse.return_value = response
                        with self.assertRaisesRegex(RuntimeError, "expected gateway source revision"):
                            gateway.request("/v1/usage", status)
                        response.read.assert_not_called()
                        connection.return_value.close.assert_called_once()

    def test_rejects_aged_or_ambiguous_scoped_responses_before_reading_the_body(self):
        path = "/v1/requests/req_Fixture"
        gateway = smoke.Gateway(smoke.origin("http://localhost:4000"), "synthetic-fixture-token", None,
                                private_api=True)
        for status in (200, 401):
            for ages in (("19",), ("-1",), ("0", "0")):
                with self.subTest(status=status, ages=ages):
                    headers = HTTPMessage()
                    headers["Cache-Control"] = "private, no-store"
                    for age in ages:
                        headers["Age"] = age
                    response = Mock(status=status, headers=headers)
                    response.read.return_value = b"{}"
                    with patch.object(smoke, "HTTPConnection") as connection:
                        connection.return_value.getresponse.return_value = response
                        with self.assertRaisesRegex(RuntimeError, "fresh, private, non-storable"):
                            gateway.request(path, status)
                        response.read.assert_not_called()
                        connection.return_value.close.assert_called_once()

    def test_accepts_private_responses_with_age_zero_or_no_age(self):
        gateway = smoke.Gateway(smoke.origin("http://localhost:4000"), None, None, private_api=True)
        for age in (None, "0"):
            with self.subTest(age=age):
                headers = HTTPMessage()
                headers["Cache-Control"] = "private, no-store"
                if age is not None:
                    headers["Age"] = age
                response = Mock(status=200, headers=headers)
                response.read.return_value = b"{}"
                with patch.object(smoke, "HTTPConnection") as connection:
                    connection.return_value.getresponse.return_value = response
                    self.assertEqual(gateway.request("/v1/usage"), (b"{}", headers))


class SavedMediaVerificationTest(unittest.TestCase):
    def test_saved_image_formats_are_verified_against_their_receipts(self):
        path = "/v1/requests/req_Fixture"
        artifact_path = path + "/artifacts/0"
        payload = b"synthetic artifact bytes"
        digest = sha256(payload).hexdigest()
        for mime in ("image/png", "image/jpeg", "image/webp", "image/gif", "image/svg+xml"):
            with self.subTest(mime=mime):
                output = {"url": artifact_path, "content_type": mime,
                          "artifact": {"slot": 0, "sha256": digest, "byte_length": len(payload)}}
                headers = HTTPMessage()
                headers["Content-Type"] = mime
                headers["X-TokenCraft-Content-Sha256"] = digest
                gateway = Mock()
                gateway.json.return_value = {"result": {"images": [output]}}, {}
                gateway.request.return_value = payload, headers

                _, paths = smoke.verify_saved_result(gateway, path)
                self.assertEqual(paths, [artifact_path])
                gateway.request.assert_called_once_with(artifact_path, max_bytes=len(payload))

                gateway.request.return_value = b"x" * len(payload), headers
                with self.assertRaisesRegex(RuntimeError, "artifact digest did not match"):
                    smoke.verify_saved_result(gateway, path)

                gateway.request.reset_mock()
                output["content_type"] = "video/mp4"
                with self.assertRaisesRegex(RuntimeError, "unexpected media type"):
                    smoke.verify_saved_result(gateway, path)
                gateway.request.assert_not_called()


class FalPilotSubmissionTest(unittest.TestCase):
    def test_paid_smoke_pins_cost_and_submits_one_request(self):
        offer = smoke.FAL_PILOT
        run = "release-smoke-fixture"
        usage = {"totals": {"requests": 0}}
        catalog = {"offers": [{"id": offer.id, "provider": offer.provider,
                              "adapter": "connector_queue", "upstream_model": offer.upstream_model}]}
        quoted_input = {"model": offer.model, "provider": offer.provider,
                        "max_total_usd_nanos": offer.estimated_usd_nanos,
                        "workload": {"kind": "image", "count": 1, "aspect_ratio": offer.aspect_ratio}}
        quote = {"id": "quote_fixture", "selected_offer_id": offer.id, "pinned_offer_id": offer.id,
                 "input": quoted_input, "candidates": [{"offer_id": offer.id, "provider": offer.provider,
                                                        "estimated_usd_nanos": offer.estimated_usd_nanos}]}
        receipt = {"id": "req_Fixture", "status_url": "/v1/requests/req_Fixture"}
        trace = {"TokenCraft-Trace-Id": "test-trace"}
        gateway = Mock()
        gateway.json.side_effect = [(usage, {}), (catalog, {}), (quote, {}), (receipt, trace)]
        with redirect_stdout(StringIO()):
            smoke.admit(gateway, gateway, run, offer, replay=False)
        self.assertEqual(gateway.json.call_args_list[-2:], [
            call(f"/v1/quotes/scoped?pinned_offer_id={offer.id}", body=quoted_input),
            call("/v1/requests", 202, body={
                "quote_id": quote["id"], "pinned_offer_id": offer.id, "input": quoted_input,
                "app_ref": run, "image_prompt": "Synthetic TokenCraft release check",
            }, idempotency_key=run),
        ])
        self.assertEqual(gateway.json.call_count, 4)

        gateway.reset_mock()
        quote["candidates"][0]["estimated_usd_nanos"] += 1
        gateway.json.side_effect = [(usage, {}), (catalog, {}), (quote, {})]
        with self.assertRaisesRegex(RuntimeError, "expected cost"):
            smoke.admit(gateway, gateway, run, offer, replay=False)
        self.assertEqual(gateway.json.call_count, 3)


class CappedMediaSubmissionTest(unittest.TestCase):
    def test_video_uses_shortest_clip_and_checks_the_cap_before_submitting(self):
        offer = {"id": "video_offer", "provider": "self_hosted", "model": "video", "upstream_model": "supplier-video",
                 "adapter": "connector_queue", "pricing": {"kind": "video", "durations_seconds": [8, 4, 6],
                                                          "resolution": "720p", "aspect_ratios": ["16:9"]},
                 "capabilities": [{"kind": "text_to_video", "output": {"formats": ["mp4"]}}]}
        terms = {"model": "video", "provider": "self_hosted", "max_total_usd_nanos": 500,
                 "workload": {"kind": "video", "duration_seconds": 4, "aspect_ratio": "16:9", "resolution": "720p"},
                 "operation": {"kind": "text_to_video", "output": {"format": "mp4"}}}
        quote = {"id": "quote_fixture", "selected_offer_id": offer["id"], "pinned_offer_id": offer["id"], "input": terms,
                 "candidates": [{"offer_id": offer["id"], "provider": "self_hosted", "estimated_usd_nanos": 400}]}
        request_id = "req_Fixture"
        gateway = Mock()

        def before_submit(response):
            return [({"totals": {"requests": 0}}, {}), ({"offers": [offer]}, {}), (response, {})]

        gateway.json.side_effect = before_submit(quote) + [
            ({"id": request_id, "status_url": f"/v1/requests/{request_id}"}, {"TokenCraft-Trace-Id": "synthetic"})]
        with redirect_stdout(StringIO()):
            found = smoke.admit_capped_media(gateway, "fixture", offer["id"], 500)
        self.assertEqual(found[0], request_id)
        self.assertEqual(found[-1].estimated_usd_nanos, 400)
        self.assertEqual(gateway.json.call_args_list[-2:], [
            call("/v1/quotes/scoped?pinned_offer_id=video_offer", body=terms),
            call("/v1/requests", 202, body={"video_prompt": "A slow turntable view of a blue ceramic cube.",
                                            "app_ref": "fixture", "input": terms, "quote_id": "quote_fixture",
                                            "pinned_offer_id": "video_offer"}, idempotency_key="fixture"),
        ])
        for invalid in ({**quote, "candidates": [{**quote["candidates"][0], "estimated_usd_nanos": 501}]},
                        {**quote, "input": {**terms, "fallback_offer_ids": ["unreviewed_offer"]}},
                        {**quote, "input": {**terms, "max_total_usd_nanos": 501}}):
            with self.subTest(quote=invalid):
                gateway.reset_mock()
                gateway.json.side_effect = before_submit(invalid)
                with self.assertRaisesRegex(RuntimeError, "cap|estimate"):
                    smoke.admit_capped_media(gateway, "fixture", offer["id"], 500)
                self.assertEqual(gateway.json.call_count, 3)

    def test_speech_uses_scoped_discovery_and_native_attribution(self):
        terms = {"model": "speech", "max_total_usd_nanos": 1000,
                 "workload": {"kind": "inference", "operation": "speech_synthesis", "units": 25},
                 "operation": {"kind": "speech_synthesis", "output": {"format": "wav"}, "speech_voice": "studio"}}
        gateway = Mock()
        gateway.json.side_effect = [({"totals": {"requests": 0}}, {}),
                                    ({"offers": [{"id": "speech_offer", "provider": "self_hosted",
                                                  "response_formats": ["wav"], "voices": ["studio"]}]}, {}),
                                    ({"id": "quote_fixture", "selected_offer_id": "speech_offer", "input": terms,
                                      "pinned_offer_id": "speech_offer", "candidates": [{"offer_id": "speech_offer",
                                      "provider": "self_hosted", "estimated_usd_nanos": 500}]}, {}),
                                    ({"id": "req_Fixture", "status_url": "/v1/requests/req_Fixture"},
                                     {"TokenCraft-Trace-Id": "synthetic"})]
        with redirect_stdout(StringIO()):
            smoke.admit_capped_media(gateway, "fixture", "speech_offer", 1000, speech_model="speech", voice="studio")
        self.assertEqual(gateway.json.call_args_list[1:], [
            call("/v1/audio/speech/models/speech"),
            call("/v1/quotes/scoped?pinned_offer_id=speech_offer", body=terms),
            call("/v1/inference", 202, body={"model": "speech", "max_total_usd_nanos": 1000,
                                             "input": {"type": "speech_synthesis", "text": "TokenCraft release check.",
                                                       "voice": "studio"}, "quote_id": "quote_fixture",
                                             "pinned_offer_id": "speech_offer"}, idempotency_key="fixture", app_ref="fixture"),
        ])

    def test_live_media_rejects_a_missing_cap_or_revision_before_connecting(self):
        for arguments in (["--max-cost-usd-nanos", "500"], ["--revision", REVISION]):
            args = ["smoke_authenticated_gateway.py", "--api", "https://api.example.test", "--video-offer", "video", *arguments]
            with (patch.object(sys, "argv", args), patch.object(smoke, "Gateway") as gateway,
                  redirect_stderr(StringIO())):
                with self.assertRaises(SystemExit) as failure:
                    smoke.main()
                self.assertEqual(failure.exception.code, 2)
                gateway.assert_not_called()


if __name__ == "__main__":
    unittest.main()
