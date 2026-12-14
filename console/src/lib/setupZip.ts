// 分发脚本的 zip 安装包打包（纯前端，无依赖）。
//
// 为什么要包一层 zip：浏览器直接下载 .command 文本，一是丢执行位（双击报「没有权限」），
// 二是带 com.apple.quarantine 隔离属性（双击被 Gatekeeper 硬拦，且脚本类没有「仍要打开」以外
// 的豁免路径）。zip 能把 0755 执行位随包携带（Archive Utility / unzip 解压时恢复），于是：
// - 经微信等**不打隔离属性**的通道传给用户 → 解压后直接双击就能跑（真机实测）；
// - 经浏览器/飞书等**会打隔离属性**的通道 → 解压物继承隔离，首次双击被拦后到
//   系统设置 → 隐私与安全性 点「仍要打开」，之后双击即可（纯 GUI，无需终端）；
// - 终端 `bash 脚本` 的老路始终可用。
// 双击直跑且零确认在现代 macOS 上只有「签名 + 公证」一条路，zip + 执行位是无开发者证书下的最优解。

/** IEEE CRC32 查表实现（zip 必需）。 */
const CRC_TABLE = (() => {
  const t = new Uint32Array(256);
  for (let n = 0; n < 256; n++) {
    let c = n;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    t[n] = c >>> 0;
  }
  return t;
})();

function crc32(data: Uint8Array): number {
  let c = 0xffffffff;
  for (let i = 0; i < data.length; i++) c = CRC_TABLE[(c ^ data[i]) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}

/** DOS 时间戳（zip 头要求的格式，本地时间，2 秒精度）。 */
function dosDateTime(d: Date): { time: number; date: number } {
  return {
    time: (d.getHours() << 11) | (d.getMinutes() << 5) | (d.getSeconds() >> 1),
    date: ((((d.getFullYear() - 1980) & 0x7f) << 9) | ((d.getMonth() + 1) << 5) | d.getDate()) & 0xffff,
  };
}

interface ZipEntry {
  /** 包内路径（UTF-8，用 / 分隔）。 */
  name: string;
  /** 文本内容（按 UTF-8 编码写入）。 */
  data: string;
  /** Unix 权限位，如 0o755；解压时恢复，双击可执行的关键。 */
  mode: number;
}

/** 生成存储式（不压缩）zip：version-made-by=Unix，external attrs 携带 mode，文件名带 UTF-8 标志。
 *  脚本只有十几 KB，不压缩换取实现简单、无依赖。 */
function buildZip(entries: ZipEntry[]): Blob {
  const enc = new TextEncoder();
  const now = dosDateTime(new Date());
  const parts: Uint8Array[] = [];
  const central: Uint8Array[] = [];
  let offset = 0;

  for (const e of entries) {
    const name = enc.encode(e.name);
    const data = enc.encode(e.data);
    const crc = crc32(data);

    const local = new DataView(new ArrayBuffer(30));
    local.setUint32(0, 0x04034b50, true); // local file header
    local.setUint16(4, 20, true); // version needed
    local.setUint16(6, 0x0800, true); // flags：文件名为 UTF-8
    local.setUint16(8, 0, true); // method：stored
    local.setUint16(10, now.time, true);
    local.setUint16(12, now.date, true);
    local.setUint32(14, crc, true);
    local.setUint32(18, data.length, true);
    local.setUint32(22, data.length, true);
    local.setUint16(26, name.length, true);
    local.setUint16(28, 0, true);
    parts.push(new Uint8Array(local.buffer), name, data);

    const cen = new DataView(new ArrayBuffer(46));
    cen.setUint32(0, 0x02014b50, true); // central directory header
    cen.setUint16(4, (3 << 8) | 20, true); // version made by：3=Unix（external attrs 才被解读为 mode）
    cen.setUint16(6, 20, true);
    cen.setUint16(8, 0x0800, true);
    cen.setUint16(10, 0, true);
    cen.setUint16(12, now.time, true);
    cen.setUint16(14, now.date, true);
    cen.setUint32(16, crc, true);
    cen.setUint32(20, data.length, true);
    cen.setUint32(24, data.length, true);
    cen.setUint16(28, name.length, true);
    cen.setUint32(38, ((0o100000 | e.mode) << 16) >>> 0, true); // 高 16 位=Unix st_mode（普通文件+权限）
    cen.setUint32(42, offset, true);
    central.push(new Uint8Array(cen.buffer), name);
    offset += 30 + name.length + data.length;
  }

  const centralSize = central.reduce((s, c) => s + c.length, 0);
  const eocd = new DataView(new ArrayBuffer(22));
  eocd.setUint32(0, 0x06054b50, true); // end of central directory
  eocd.setUint16(8, entries.length, true);
  eocd.setUint16(10, entries.length, true);
  eocd.setUint32(12, centralSize, true);
  eocd.setUint32(16, offset, true);
  return new Blob([...parts, ...central, new Uint8Array(eocd.buffer)] as BlobPart[], {
    type: "application/zip",
  });
}

export interface SetupZipOpts {
  /** zip、包内文件夹与脚本的基名（不含扩展名），如 codex-fflocore-glm-5.2-setup。 */
  baseName: string;
  /** 展示用应用名，如 "Claude Code"。 */
  appLabel: string;
  /** 生成的 .command 脚本内容（来自 launchScripts.ts）。 */
  script: string;
}

/** 把分发脚本打成 zip 安装包：<基名>/<基名>.command（0755）+ 使用说明.txt。
 *  统一放进一层文件夹，保证解压产物聚在一起。 */
export function packSetupZip(opts: SetupZipOpts): { filename: string; blob: Blob } {
  const commandName = `${opts.baseName}.command`;
  const readme = `FFLOCore · ${opts.appLabel} 一键接入包
=========================================

双击「${commandName}」→ 自动写好配置并启动 ${opts.appLabel}。

若双击提示「Apple 无法验证 / 无法打开」（浏览器、飞书等下载的文件会被 macOS
标记一次）：
  系统设置 → 隐私与安全性 → 拉到底部 → 点「仍要打开」 → 再双击一次。
  仅首次需要。经微信等方式传输的压缩包通常没有该标记，解压后可直接双击。

习惯终端的话，等价做法：bash ${commandName}

脚本写入任何配置文件前都会先做时间戳备份（*.fflocore-bak.*），可随时回退。
`;
  return {
    filename: `${opts.baseName}.zip`,
    blob: buildZip([
      { name: `${opts.baseName}/${commandName}`, data: opts.script, mode: 0o755 },
      { name: `${opts.baseName}/使用说明.txt`, data: readme, mode: 0o644 },
    ]),
  };
}
