/// <reference types="vite/client" />

/** 由 vite.config.ts 在构建/开发时直接从根 Cargo.toml [workspace.package].version 注入。 */
declare const __APP_VERSION__: string;
