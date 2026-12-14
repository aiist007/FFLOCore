//! 中立生成类型（与具体上游协议解耦）——provider 把各家 wire 形归一到这里，gateway 只认这套。
//!
//! 切片 1 图像同步；切片 2（本批）增视频异步 job：[`VideoGenerationRequest`] + [`JobStatus`] 状态机 +
//! [`UpstreamJobRef`]（内部映射，绝不外泄）+ [`JobPoll`]/[`VideoArtifactRef`]。

/// 中立图像生成请求。`prompt` 必填；`input_images` 非空 = 图生图/编辑（否则纯文生图）。
#[derive(Debug, Clone, Default)]
pub struct ImageGenerationRequest {
    pub prompt: String,
    /// 参考/编辑输入图（base64）。空 = 纯文生图。
    pub input_images: Vec<InputImage>,
    /// 宽高比（如 `16:9`）。`None` = 用上游默认。
    pub aspect_ratio: Option<String>,
    /// 分辨率档（Gemini：`1K`/`2K`/`4K`）。`None` = 用上游默认。
    pub image_size: Option<String>,
}

/// 图生图的输入参考图（内联 base64，对偶上游 inlineData）。
#[derive(Debug, Clone)]
pub struct InputImage {
    pub mime_type: String,
    /// 标准 base64（带 padding），原样透传给上游 inlineData.data。
    pub data_base64: String,
}

/// 一张**已解码**的产物（二进制字节 + MIME）。
///
/// 手写 `Debug`：**绝不**把图字节灌进日志/审计（单张 1K~4K 可达数 MB，base64 更甚），仅露长度/MIME。
#[derive(Clone)]
pub struct GeneratedArtifact {
    pub bytes: Vec<u8>,
    pub mime_type: String,
}

impl std::fmt::Debug for GeneratedArtifact {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeneratedArtifact")
            .field("mime_type", &self.mime_type)
            .field("bytes_len", &self.bytes.len())
            .finish()
    }
}

/// 生成用量（**token 制**）。切片 1 图像按图 token 计费——gateway 映射到 `IrUsage`（output_tokens）入既有账本，
/// 故无需改 metering schema（ADR 0017 D4：非 token 维度=按秒，由切片 2 视频逼出）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GenerationUsage {
    pub input_tokens: u64,
    /// 含输出图 token（Gemini 把图算成 candidatesTokenCount 输出 token）。
    pub output_tokens: u64,
    pub total_tokens: u64,
}

/// 图像生成结果（provider 归一后回 gateway）。
#[derive(Debug, Clone)]
pub struct ImageGenerationOutcome {
    /// 上游实际模型 id（归因/计费用；客户端面基名由 gateway 维护）。
    pub model: String,
    /// 至少一张（空则 provider 报 `NoArtifact`，不构造空结果）。
    pub artifacts: Vec<GeneratedArtifact>,
    /// 模型随图附带的文字说明（Gemini parts 里的 text 部分），可空。
    pub text: Option<String>,
    pub usage: GenerationUsage,
}

// ───────────────────────── 音频同步（切片 3b，文生音 TTS，ADR 0017 §4 音频在范围内）─────────────────────────

/// 中立文生音（TTS）请求（与具体上游解耦）。`text` 必填（要朗读的文本）；其余可空（用上游默认）。
///
/// 与图像同属**近同步小产物**（ADR 0017 §4），骨架复用图像路径。小米 MiMo TTS 走 chat-completions wire：
/// `text` → `messages[].role="assistant"` content；`style` → `user` content（风格指令，不被朗读）；
/// `voice`/`format` → `audio` 对象。各家 provider 自行翻译到上游 wire，gateway 只认这套中立形。
#[derive(Debug, Clone, Default)]
pub struct AudioGenerationRequest {
    /// 要朗读/合成的文本（必填）。
    pub text: String,
    /// 音色（如 MiMo 预置 `冰糖`/`Chloe`；voiceclone 可传 `data:audio/...;base64,` 样本）。`None` = 上游默认。
    pub voice: Option<String>,
    /// 音频格式档（`wav`/`mp3`/`pcm16` 等）。`None` = provider 默认（落文件用 `wav`/`mp3`）。
    pub audio_format: Option<String>,
    /// 自然语言指令，进上游 `user` 角色（**不会被朗读**）。`None` = 无。语义随模型：基础合成 = 风格/情绪指令
    /// （如「用轻快上扬的语气」）；`voicedesign` = **音色描述**（如「温柔治愈系女声」，该模型下为必填的设计输入）。
    pub style: Option<String>,
}

/// 文生音结果（provider 归一后回 gateway）。产物 = 单条音频（字节 + MIME）。
#[derive(Debug, Clone)]
pub struct AudioGenerationOutcome {
    /// 上游实际模型 id（归因/计费用）。
    pub model: String,
    /// 合成的音频产物（解码后字节 + MIME，如 `audio/wav`/`audio/mpeg`）。
    pub artifact: GeneratedArtifact,
    /// 用量（响应仍按 token 形状复用既有账本；MiMo TTS 计费按字符，限时免费期模型库登记为 0 元/字符）。
    pub usage: GenerationUsage,
}

// ───────────────────────── 视频异步 job（切片 2，ADR 0017 D2/D7）─────────────────────────

/// 中立视频生成请求（与具体上游解耦）。`prompt` 必填；其余可空（用上游默认）。
///
/// 切片 2 最简形：文生视频（仅 `prompt`）+ 可选首帧图生视频（`first_frame_image_url`）。
#[derive(Debug, Clone, Default)]
pub struct VideoGenerationRequest {
    pub prompt: String,
    /// 宽高比（如 `16:9`/`adaptive`）。`None` = 用上游默认。
    pub aspect_ratio: Option<String>,
    /// 分辨率档（如 `720p`/`1080p`）。`None` = 用上游默认。
    pub resolution: Option<String>,
    /// 时长（秒）。`None` = 用上游默认。
    pub duration_seconds: Option<u32>,
    /// 首帧参考图 URL（图生视频；须公网可达，上游自取）。`None` = 纯文生视频。
    /// **Seedance 用此**（上游 `image_url`）；Veo 不接受 URL（须 inline，见 [`Self::first_frame_image_inline`]）。
    pub first_frame_image_url: Option<String>,
    /// 首帧参考图**内联 base64**（图生视频）。`None` = 纯文生视频。
    /// **Veo 用此**（上游 `instances[].image.inlineData`，不接受 URL）；Seedance 不消费此字段（用 URL）。
    pub first_frame_image_inline: Option<InputImage>,
    /// 是否打水印（默认 `false`）。
    pub watermark: bool,
}

/// 上游异步任务句柄（如 Seedance task id）。**内部映射、绝不外泄客户端**——客户端只见网关签发的 job_id
/// （承重正确性见 ADR 0017 §3）。是 id 非密钥，故 `Debug` 可见（便于排障）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamJobRef(pub String);

/// 生成 job 状态机（ADR 0017 §3）：`Pending → Running → Succeeded | Failed | Expired`
/// （同步标的直接落终态）。各家上游状态串归一到这套（如 Seedance `queued`→`Pending`、`cancelled`→`Failed`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    Expired,
}

impl JobStatus {
    /// 终态（不再轮询/回源）。
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            JobStatus::Succeeded | JobStatus::Failed | JobStatus::Expired
        )
    }

    /// 小写串（落 PG `status` 列 / 客户端面）。
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Pending => "pending",
            JobStatus::Running => "running",
            JobStatus::Succeeded => "succeeded",
            JobStatus::Failed => "failed",
            JobStatus::Expired => "expired",
        }
    }

    /// 从中立串解析（PG 读回 / 测试）；未知串 → `None`。
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(JobStatus::Pending),
            "running" => Some(JobStatus::Running),
            "succeeded" => Some(JobStatus::Succeeded),
            "failed" => Some(JobStatus::Failed),
            "expired" => Some(JobStatus::Expired),
            _ => None,
        }
    }
}

/// 轮询上游任务的归一结果（provider 回 gateway）。
#[derive(Debug, Clone)]
pub struct JobPoll {
    pub status: JobStatus,
    /// 仅 `Succeeded` 时 `Some`：上游产物 URL（**短时效**，gateway 须立即下载转存自家 S3）+ 用量。
    pub artifact: Option<VideoArtifactRef>,
    /// 失败/过期的简短脱敏原因（可空）；绝不回显敏感原文。
    pub detail: Option<String>,
}

/// 成功 job 的上游产物引用（**短时效 URL** + 用量）。
#[derive(Debug, Clone)]
pub struct VideoArtifactRef {
    /// 上游产物 URL（Seedance mp4，TOS 24h 过期）——**绝不回客户端**，仅 gateway 回源下载转存用。
    pub video_url: String,
    pub usage: GenerationUsage,
}
