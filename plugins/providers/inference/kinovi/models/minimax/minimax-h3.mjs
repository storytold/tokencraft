import { maxInt32, videoSpec } from '../specs.mjs';

const minimaxH3MaxSpec = videoSpec({
  resolutions: new Set(['480p', '768p']),
  resolutionField: 'resolution',
  minDuration: 5,
  maxDuration: 15,
  maxSeed: null,
});

export const minimaxH3Models = [
  ['minimax-h3-text-to-video', videoSpec({
    resolutions: new Set(['768p']),
    resolutionField: 'resolution',
    minDuration: 4,
    maxDuration: 15,
    maxSeed: null,
  })],
  ['minimax-h3-max-text-to-video', minimaxH3MaxSpec],
  ['minimax-h3-max-turbo-text-to-video', minimaxH3MaxSpec],
  ['minimax-h3-instant-text-to-video', videoSpec({
    resolutions: new Set(['480p', '768p']),
    resolutionField: 'resolution',
    minDuration: 4,
    maxDuration: 15,
    maxPromptBytes: 4_000,
    maxSeed: maxInt32,
  })],
];
