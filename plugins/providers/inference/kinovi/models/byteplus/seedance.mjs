import { videoSpec } from '../specs.mjs';

export const legacyModel = 'seedance-20';

export const seedanceModels = [
  [legacyModel, videoSpec({ durationAsString: true, resolutions: new Set(['480p', '720p', '1080p']) })],
  ['seedance2-fast', videoSpec({ resolutions: new Set(['480p', '720p']) })],
  ['seedance2.0-mini', videoSpec({ resolutions: new Set(['480p', '720p']) })],
  ['seedance2-5', videoSpec({ maxPromptBytes: 30_000, resolutions: new Set(['480p', '720p', '1080p']) })],
];
