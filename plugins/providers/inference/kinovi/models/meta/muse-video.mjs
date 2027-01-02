import { standardVideoAspects, videoSpec } from '../specs.mjs';

const museVideoAspects = new Set([...standardVideoAspects, '3:2', '2:3', '5:4', '4:5']);

// Kinovi documents Muse Video 2 as native 720p without an upstream resolution parameter.
export const museVideoModels = [
  ['muse-video-2', videoSpec({
    aspects: museVideoAspects,
    resolutions: new Set(['720p']),
    resolutionField: null,
    minDuration: 4,
    maxDuration: 30,
    maxPromptBytes: 15_000,
    maxSeed: null,
  })],
];
