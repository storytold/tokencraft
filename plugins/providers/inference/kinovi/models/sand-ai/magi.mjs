import { videoSpec } from '../specs.mjs';

// Kinovi documents MAGI-2 as native 1080p without an upstream resolution parameter.
export const magiModels = [
  ['magi-2/text-to-video', videoSpec({
    resolutions: new Set(['1080p']),
    resolutionField: null,
    minDuration: 4,
    maxDuration: 30,
    maxPromptBytes: 15_000,
    maxSeed: null,
  })],
];
