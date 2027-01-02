import { happyhorseModels } from './models/alibaba/happyhorse.mjs';
import { happywanModels } from './models/alibaba/happywan.mjs';
import { wanModels } from './models/alibaba/wan.mjs';
import { legacyModel, seedanceModels } from './models/byteplus/seedance.mjs';
import { seedreamModels } from './models/byteplus/seedream.mjs';
import { klingModels } from './models/kuaishou/kling.mjs';
import { museVideoModels } from './models/meta/muse-video.mjs';
import { minimaxH3Models } from './models/minimax/minimax-h3.mjs';
import { gptImageModels } from './models/openai/gpt-image.mjs';
import { magiModels } from './models/sand-ai/magi.mjs';
import { maxImageBytes, maxVideoBytes } from './models/specs.mjs';

export { legacyModel, maxImageBytes, maxVideoBytes };

// Pinned models verified against Kinovi get_model_params and TokenCraft connector.rs/artifacts.rs limits.
export const models = new Map([
  ...seedanceModels,
  ...seedreamModels,
  ...wanModels,
  ...happywanModels,
  ...happyhorseModels,
  ...klingModels,
  ...minimaxH3Models,
  ...magiModels,
  ...museVideoModels,
  ...gptImageModels,
]);
