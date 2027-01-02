import { videoSpec } from '../specs.mjs';

export const legacyModel = 'seedance-20';

// Kinovi documents duration as an integer from 4 to 15 for Seedance 2.0, Fast, and Mini,
// and from 4 to 30 for Seedance 2.5, 2.5 Flash, 2.6, and 2.6 Flash.
// Kinovi's 4k option on Seedance 2.6 is omitted because TokenCraft's gateway video_size()
// requires <short>p labels and enforces an 8 MiB video artifact cap.
const seedance20Duration = { minDuration: 4, maxDuration: 15 };
const seedance25Duration = { minDuration: 4, maxDuration: 30, maxPromptBytes: 30_000 };

export const seedanceModels = [
  [legacyModel, videoSpec({ ...seedance20Duration, durationAsString: true, resolutions: new Set(['480p', '720p', '1080p']) })],
  ['seedance2-fast', videoSpec({ ...seedance20Duration, resolutions: new Set(['480p', '720p']) })],
  ['seedance2.0-mini', videoSpec({ ...seedance20Duration, resolutions: new Set(['480p', '720p']) })],
  ['seedance2-5', videoSpec({ ...seedance25Duration, resolutions: new Set(['480p', '720p', '1080p']) })],
  ['seedance2-5-flash', videoSpec({ ...seedance25Duration, resolutions: new Set(['480p', '720p']) })],
  ['seedance2-6-text-to-video', videoSpec({ ...seedance25Duration, resolutions: new Set(['720p', '1080p']) })],
  ['seedance2-6-flash-text-to-video', videoSpec({ ...seedance25Duration, resolutions: new Set(['480p', '720p', '1080p']) })],
];
