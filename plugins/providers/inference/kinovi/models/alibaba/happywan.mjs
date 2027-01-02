import { videoSpec } from '../specs.mjs';

// Kinovi documents duration as an integer from 2 to 45 for both HappyWan text-to-video models.
// Kinovi's 4k option on HappyWan Prime is omitted because TokenCraft's gateway video_size()
// requires <short>p labels and enforces an 8 MiB video artifact cap.
const happywanSpec = videoSpec({
  resolutions: new Set(['480p', '720p', '1080p']),
  minDuration: 2,
  maxDuration: 45,
  maxPromptBytes: 25_000,
  maxSeed: null,
});

export const happywanModels = [
  ['happywan-text-to-video', happywanSpec],
  ['happywan-prime-text-to-video', happywanSpec],
];
