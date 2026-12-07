import React from "react";
import { createRoot } from "react-dom/client";
import App from "./App";
import "./index.css";

// 全局禁用 WebView 默认右键菜单（返回/刷新/另存为/打印…）。
// 例外：真正的输入框/文本域保留原生菜单（复制/粘贴）；终端、文件面板、
// 连接列表等自定义菜单会在自己的 contextmenu 处理里 preventDefault，
// 这里看到 defaultPrevented 就不再干预（React 根容器先于 document 收到冒泡事件）。
document.addEventListener("contextmenu", (e) => {
  if (e.defaultPrevented) return;
  const el = e.target as HTMLElement | null;
  if (el?.closest?.("input, textarea, [contenteditable='true']")) return;
  e.preventDefault();
});

createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    <App />
  </React.StrictMode>,
);
