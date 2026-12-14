import assert from "node:assert/strict";
import { getGenMediaModelOptions } from "../src/lib/genmedia.ts";

const status = {
  image: { models: ["gemini-3-pro-image", "shared-image"] },
  image_sensenova: { models: ["sensenova-image-a", "shared-image", "sensenova-image-b"] },
  audio: { models: ["mimo-v2.5-tts"] },
  video_seedance: { models: ["seedance-v1"] },
  video_veo: { models: ["veo-v1"] },
};

assert.deepEqual(
  getGenMediaModelOptions("image", status),
  ["gemini-3-pro-image", "shared-image", "sensenova-image-a", "sensenova-image-b"],
  "图像测试选项应包含 Gemini 和 SenseNova 的全部已添加模型并去重",
);
