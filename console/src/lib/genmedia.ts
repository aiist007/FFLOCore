import type { GenMediaStatusResponse } from "../api/types";

type GenMediaKind = "image" | "audio" | "video";

/** 按生成类型合并「添加音视频模型」返回的模型白名单，保留顺序并去重。 */
export function getGenMediaModelOptions(
  kind: GenMediaKind,
  status: Pick<
    GenMediaStatusResponse,
    "image" | "image_sensenova" | "video_seedance" | "video_veo" | "audio"
  > | null,
): string[] {
  if (!status) return [];

  const models =
    kind === "image"
      ? [...status.image.models, ...status.image_sensenova.models]
      : kind === "audio"
        ? status.audio.models
        : [...status.video_seedance.models, ...status.video_veo.models];
  return [...new Set(models)];
}
