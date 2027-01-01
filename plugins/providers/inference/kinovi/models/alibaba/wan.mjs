import { maxInt32, videoSpec } from '../specs.mjs';

const wan3VideoAspects = new Set(['1:1', '3:4', '4:3', '16:9', '9:16']);

const wan3Spec = videoSpec({
  aspects: wan3VideoAspects,
  resolutions: new Set(['480p', '720p', '1080p']),
  maxPromptBytes: 20_000,
  maxSeed: maxInt32,
});

export const wanModels = [
  ['wan3.0-text-to-video', wan3Spec],
  ['wan3.0-prime-text-to-video', wan3Spec],
];
