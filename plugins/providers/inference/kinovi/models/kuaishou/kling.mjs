import { videoSpec } from '../specs.mjs';

// Kinovi's 4k option on Kling 4.0 is omitted because TokenCraft's gateway video_size()
// requires <short>p labels and enforces an 8 MiB video artifact cap.
export const klingModels = [
  ['kling-4.0/text-to-video', videoSpec({
    resolutions: new Set(['720p', '1080p']),
    resolutionField: 'resolution',
    minDuration: 3,
    maxDuration: 30,
    maxPromptBytes: 26_000,
    maxSeed: null,
  })],
  ['kling-4.5/text-to-video', videoSpec({
    resolutions: new Set(['480p', '1080p']),
    resolutionField: 'resolution',
    minDuration: 3,
    maxDuration: 45,
    maxPromptBytes: 52_000,
    maxSeed: null,
  })],
];
