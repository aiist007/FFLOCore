// 极简 SSE 解析：把 fetch 的 ReadableStream 拆成 { event, data } 记录。
// 网关四协议流式形态各异（Chat data 帧 / Anthropic·Responses 事件型 / Gemini 部分响应），
// 故只做协议无关的「事件切分」，文本增量的抽取交给各协议提取器（见 client.ts）。

export interface SseRecord {
  event: string | null;
  data: string;
}

export async function* parseSse(
  body: ReadableStream<Uint8Array>,
  signal?: AbortSignal,
): AsyncGenerator<SseRecord> {
  const reader = body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";

  try {
    while (true) {
      if (signal?.aborted) break;
      const { done, value } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      buffer = buffer.replace(/\r\n/g, "\n");

      // SSE 以空行（\n\n）分隔事件块。
      let sep: number;
      while ((sep = buffer.indexOf("\n\n")) !== -1) {
        const block = buffer.slice(0, sep);
        buffer = buffer.slice(sep + 2);
        const rec = parseBlock(block);
        if (rec) yield rec;
      }
    }
    // 收尾：flush 残块。
    const rec = parseBlock(buffer);
    if (rec) yield rec;
  } finally {
    try {
      reader.releaseLock();
    } catch {
      /* 已释放 */
    }
  }
}

function parseBlock(block: string): SseRecord | null {
  if (!block.trim()) return null;
  let event: string | null = null;
  const dataLines: string[] = [];
  for (const line of block.split("\n")) {
    if (line.startsWith(":")) continue; // 注释/心跳
    if (line.startsWith("event:")) {
      event = line.slice(6).trim();
    } else if (line.startsWith("data:")) {
      dataLines.push(line.slice(5).replace(/^ /, ""));
    }
  }
  if (dataLines.length === 0 && event === null) return null;
  return { event, data: dataLines.join("\n") };
}
