import { imageSpec, maxInt32 } from '../specs.mjs';

const seedreamAspects = new Set(['1:1', '4:3', '3:4', '16:9', '9:16', '3:2', '2:3', '21:9']);

// Seedream 5.5 accepts a signed 32-bit seed and opaque or transparent backgrounds.
const seedream55 = {
  aspects: seedreamAspects,
  formats: new Set(['png', 'jpeg']),
  backgrounds: new Set(['opaque', 'transparent']),
  maxPromptBytes: 5_000,
  supportsSeed: true,
  maxSeed: maxInt32,
};

export const seedreamModels = [
  ['seedream-5.0-pro', imageSpec({
    aspects: seedreamAspects,
    pngResolution: '1k',
    formats: new Set(['png', 'jpeg']),
  })],
  ['seedream-5.5', imageSpec(seedream55)],
  ['seedream-5.5-edit', imageSpec({ ...seedream55, kind: 'image_edit', requiresSource: true })],
];
