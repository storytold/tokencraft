import { maxInt32, videoSpec } from '../specs.mjs';

export const happyhorseModels = [
  ['happyhorse1.0', videoSpec({
    resolutions: new Set(['720p', '1080p']),
    maxSeed: maxInt32,
    happyhorseMode: true,
  })],
];
