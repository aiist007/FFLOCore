import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

// 开发期把控制面/数据面请求同源代理到网关，绕开后端当前未挂 CORS 的限制。
// 网关地址可用环境变量覆盖：FFLOCORE_GATEWAY=http://host:port npm run dev
const gateway = process.env.FFLOCORE_GATEWAY ?? "http://127.0.0.1:9999";

// 网关实际暴露的路由前缀（见 crates/fflocore-gateway/src/app.rs）。
// /metrics:概览 KPI 解析 Prometheus 文本(P1 读侧基座)。
const proxyPaths = ["/healthz", "/readyz", "/metrics", "/admin", "/v1", "/v1beta"];

export default defineConfig({
  plugins: [react()],
  server: {
    // 监听所有地址（IPv4 + IPv6），让 localhost / 127.0.0.1 / 局域网 IP 都能访问。
    host: true,
    port: 5174,
    proxy: Object.fromEntries(
      proxyPaths.map((p) => [
        p,
        { target: gateway, changeOrigin: true },
      ]),
    ),
  },
});
