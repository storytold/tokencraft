# TokenCraft Kinovi plugin

This service connects TokenCraft to Kinovi's task API for text-to-video and text-to-image requests. The [model registry](models.mjs) lists the supported upstream IDs. Configure the offers and rates separately in your operator catalog.

## Supported models

### Text-to-video (MP4 up to 8 MiB)

| Family | Models | Constraints |
| --- | --- | --- |
| [BytePlus Seedance](models/byteplus/seedance.mjs) | `seedance-20`, `seedance2-fast`, `seedance2.0-mini`, `seedance2-5`, `seedance2-5-flash`, `seedance2-6-text-to-video`, `seedance2-6-flash-text-to-video` | 2.0/Fast/Mini: 4–15 s (`fast`/`mini` 480p–720p). 2.5/2.6: 4–30 s (`2-5-flash` 480p–720p; `2-6` 720p–1080p). |
| [Alibaba Wan](models/alibaba/wan.mjs) | `wan3.0-text-to-video`, `wan3.0-prime-text-to-video` | 2–30 s, 480p–1080p, 5 ratios (no `21:9`), signed 32-bit seed. |
| [Alibaba HappyWan](models/alibaba/happywan.mjs) | `happywan-text-to-video`, `happywan-prime-text-to-video` | 2–45 s, 480p–1080p, no seed. |
| [Alibaba HappyHorse](models/alibaba/happyhorse.mjs) | `happyhorse1.0` | 3–15 s, 720p–1080p, signed 32-bit seed. |
| [Kuaishou Kling](models/kuaishou/kling.mjs) | `kling-4.0/text-to-video`, `kling-4.5/text-to-video` | 4.0: 3–30 s at 720p–1080p. 4.5: 3–45 s at 480p or 1080p. No seed. |
| [MiniMax H3](models/minimax/minimax-h3.mjs) | `minimax-h3-text-to-video`, `minimax-h3-max-text-to-video`, `minimax-h3-max-turbo-text-to-video`, `minimax-h3-instant-text-to-video` | Base: 4–15 s at 768p. Max/Max Turbo: 5–15 s at 480p/768p. Instant: 4–15 s at 480p/768p with signed 32-bit seed. |
| [Sand AI MAGI-2](models/sand-ai/magi.mjs) | `magi-2/text-to-video` | 4–30 s, native 1080p, no seed. |
| [Meta Muse Video 2](models/meta/muse-video.mjs) | `muse-video-2` | 4–30 s, native 720p, standard ratios plus `3:2`, `2:3`, `5:4`, `4:5`, no seed. |

### Text-to-image (images up to 2 MiB)

| Family | Models | Constraints |
| --- | --- | --- |
| [BytePlus Seedream](models/byteplus/seedream.mjs) | `seedream-5.0-pro` | PNG (default) and JPEG. |
| [OpenAI GPT Image](models/openai/gpt-image.mjs) | `gpt-image-2`, `gpt-image-2.5-flare`, `gpt-image-2.5-sunburst` | PNG (default); check file for JPEG, WebP, quality, background, and seed support. |

The connector rejects `first_frame`, `source_image` and base64 `assets`. Use a text prompt without input media.

Seedream PNG requests specify `1k` because the upstream 2K default can exceed the image limit. The connector still enforces 2 MiB on every image, including streamed responses. Explicit JPEG requests retain the upstream resolution default.

## Run locally

Install Node.js 22. Set `KINOVI_KEY` to your API key, `TOKENCRAFT_CONNECTOR_TOKEN_KINOVI` to a generated gateway-to-plugin bearer token, and `KINOVI_ARTIFACT_ORIGINS` to a comma-separated list of reviewed HTTPS artifact origins.

```sh
npm test
npm start
```

The listener defaults to `127.0.0.1:4023`. Set `PORT` to override it. Keep `.state/` or set `TOKENCRAFT_PLUGIN_STATE` to a persistent directory with mode `0700` on a filesystem that supports hard links and atomic renames. Point to the directory itself. Run one process with its own state directory per binding.

Copy the [example binding](bindings.example.json) into your [TokenCraft profile](../README.md#start-a-plugin). Set the same service token on the gateway and plugin. Keep `KINOVI_KEY` in the plugin environment.

Use the [synthetic example](../../../../examples/connector/catalog.json) for the structure of a `connector_queue` offer in your operator catalog. Set `provider` to `kinovi` and `local_binding` to the binding name. Choose a supported upstream ID and declare the verified capabilities and reviewed rates for that model. For each `text_to_image` capability, set `"max_output_count": 1` so the gateway rejects requests for more images than the connector can deliver.

The plugin publishes a complete submission intent before contacting Kinovi and saves the task handle before acknowledging the gateway. The example binding enables [receipt lookup](../../../../docs/provider-connectors.md#recover-a-lost-submission-receipt) for saved jobs whose gateway acknowledgement was lost. A task without a confirmed supplier handle remains in reconciliation. The loopback tests cover task creation, an interrupted write, result polling, restart and file retrieval. Verify the API contract and artifact origin with your Kinovi account before a live rollout.

On success, the plugin can report the exact credit quantity from Kinovi's `recordInfo` response. Gateways opt in with `X-TokenCraft-Provider-Charge: 1` on the status poll. Reserved or refunded credits are omitted. [Kinovi billing](https://kinovi.ai/docs/credits-billing)

## Rotate the gateway service token

Set `TOKENCRAFT_CONNECTOR_TOKEN_KINOVI` on the plugin to the new token. Set `TOKENCRAFT_PREVIOUS_SERVICE_TOKEN` to the current token and `TOKENCRAFT_PREVIOUS_SERVICE_TOKEN_EXPIRES_AT` to the end of the overlap in UTC, using `YYYY-MM-DDTHH:MM:SSZ`. Start the plugin with these settings, then roll the gateway processes with the new token in the existing binding environment variable.

The plugin stops accepting the previous token at the deadline. Remove the two rotation settings once the gateway rollout is complete. Keep the binding name, origin, and revision stable so outstanding requests keep their connector identity.

## Use organization and project keys

Set `KINOVI_TENANT_KEYS=true`, leave `KINOVI_KEY` unset, and use a separate state directory. Give the plugin and its matching `"tenant_keys": true` binding an independent service bearer token of at least 32 characters. TokenCraft supplies the pinned tenant key for creation and result polling. The connector stores a per-job key tag and uses the reviewed artifact URL for downloads. TokenCraft can send its standard customer webhook after polling observes completion. [Kinovi API reference](https://dev.kinovi.ai/docs/api)
