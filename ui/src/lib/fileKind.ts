//! 文件类型分类（纯逻辑，不依赖 lucide-react / React）。
//!
//! 从 `fileIcon.tsx` 拆出，便于用 Node 原生测试覆盖后缀边界等回归用例：
//! `node --test ui/tests/fileKind.test.ts`

// 第一项注册者生效，避免后注册的通用后缀覆盖前面的专有类型（旧实现 .jar/.apk 被覆盖）。
const EXT_KIND: Record<string, string> = {};
function reg(kind: string, exts: string) {
  for (const e of exts.split(" ")) {
    if (e && !(e in EXT_KIND)) EXT_KIND[e] = kind;
  }
}

// 语言 / 源码
reg("web", "html htm xhtml xml xsl xslt css scss sass less styl vue svelte astro jsx tsx js mjs cjs");
reg("code", "ts mts cts go rb php cs swift kt kts scala groovy dart lua pl r m mm ex exs erl fs fsx clj cljs hs ml mli nim zig v sv vhd vhdl asm s sol move cairo gleam vala hx jl cr elm purs res resi");
reg("python", "py pyw ipynb pyc pyo");
reg("java", "java class jar war ear jsp gradle");
reg("native", "c h cc cpp hpp cxx hxx hh inl ipp tpp obj o a lib");
reg("rust", "rs");
reg("script", "sh bash zsh fish ksh ps1 psm1 bat cmd awk sed vbs vb");

// 结构化数据 / 配置
reg("json", "json jsonc json5 jsonl geojson ndjson webmanifest har");
reg("data", "yaml yml toml ini conf cfg properties editorconfig csv tsv proto thrift avsc");
reg("config", "config plist reg desktop service workspace code-workspace");
reg("markdown", "md markdown mdx rst adoc asciidoc org textile");
reg("text", "txt text readme license changelog notice diff patch");
reg("git", "gitignore gitattributes gitmodules gitconfig gitkeep");

// 媒体 / 文档
reg("image", "png jpg jpeg gif bmp webp ico tif tiff heic heif avif jfif pjpeg");
reg("photo", "raw cr2 nef arw dng orf rw2 pef x3f");
reg("design", "psd ai sketch figma xd fig");
reg("vector", "svg eps cdr vdw vsdm");
reg("video", "mp4 mkv avi mov wmv flv webm m4v mpg mpeg 3gp vob rmvb ogv m2ts rm asf");
reg("audio", "mp3 wav flac aac ogg oga m4a wma opus aiff aif mid midi amr ape alac");
reg("subtitle", "srt ass ssa vtt sub sbv");
reg("playlist", "m3u m3u8 pls xspf");
reg("pdf", "pdf");
reg("doc", "doc docx odt rtf tex wps pages sxw");
reg("sheet", "xls xlsx xlsm xlsb ods numbers et");
reg("slide", "ppt pptx pps ppsx odp key dps");
reg("book", "epub mobi azw azw3 prc djvu fb2 cbz cbr");
reg("mail", "eml msg mbox pst ost vcf ics");

// 归档 / 可执行 / 数据库 / 字体 / 密钥
reg("archive", "zip rar 7z tar gz tgz bz2 tbz2 xz txz zst lz4 lzma cab");
reg("disk", "iso img vhd vmdk qcow2 qcow vdi hdd dmg cue mdf");
reg("exec", "exe msi dll so dylib bin app deb rpm appimage com scr elf pkg");
reg("db", "db sqlite sqlite3 db3 mdb accdb dbf sql psql dump sqlitedb prisma duckdb");
reg("font", "ttf otf woff woff2 eot ttc pfb pfa fon");
reg("key", "key pem ppk pub ssh identity keypair");
reg("cert", "crt cer pfx p12 der cacert csr crl p7b p7c spc");
reg("secret", "gpg asc kdbx secret secrets age pgp");
reg("log", "log out err trace journal");
reg("binary", "dat dump core pdb dSYM min pack jks keystore");
reg("lock", "lock lockb shrinkwrap.yaml pnpm-lock npm-shrinkwrap");

// 3D / 电子 / 设计工程
reg("model3d", "obj fbx gltf glb stl blend dae 3ds lwo ply abc usd usdz 3mf step stp iges igs");
reg("ecad", "pcb sch kicad_pcb kicad_sch gerber gbr drill eagle schdoc pcbdoc");
reg("graphic", "ase aseprite clip painter gd nib xcf affdesign");
reg("shapes", "dwg dxf");

// 基础设施 / 容器 / 前端 / 依赖 / 安全
reg("container", "dockerfile containerfile helm chart");
reg("iac", "tf tfvars hcl terragrunt tofu nix");
reg("cloud", "serverless cloudformation");
reg("graphql", "graphql gql");
reg("frontend", "tailwind postcss");
reg("pkg", "package");
reg("env", "env");

// 大数据 / 模型 / 移动端 / 抓包
reg("bigdata", "parquet avro orc feather arrow");
reg("aimodel", "onnx pt pth safetensors gguf h5 tflite mlmodel ckpt joblib");
reg("mobile", "ipa apk aab xapk mobileprovision");
reg("pcap", "pcap pcapng cap");

// 复合后缀：必须比单后缀先命中（classify 按长度倒序扫描）。
reg("archive", "tar.gz tar.bz2 tar.xz tar.zst tar.lz4");
reg("code", "d.ts d.mts d.cts test.ts spec.ts test.tsx spec.tsx test.js spec.js");
reg("web", "min.js min.css bundle.js chunk.js");
reg("db", "sqlite-wal sqlite-shm db-wal db-shm");
reg("iac", "tfstate.backup");
reg("container", "k8s.yaml k8s.yml helm.yaml");
reg("mobile", "xcodeproj xcworkspace");

const SUFFIX_RULES = Object.entries(EXT_KIND).sort((a, b) => b[0].length - a[0].length);

const SPECIAL_NAMES: Record<string, string> = {
  dockerfile: "container",
  containerfile: "container",
  "docker-compose.yml": "container",
  "docker-compose.yaml": "container",
  "compose.yml": "container",
  "compose.yaml": "container",
  "values.yaml": "container",
  "values.yml": "container",
  "chart.yaml": "container",
  "helmfile.yaml": "container",
  "kustomization.yaml": "container",
  "kustomization.yml": "container",
  makefile: "script",
  "cmakelists.txt": "script",
  "meson.build": "script",
  justfile: "script",
  jenkinsfile: "script",
  vagrantfile: "config",
  procfile: "config",
  brewfile: "pkg",
  rakefile: "script",
  gemfile: "pkg",
  pipfile: "pkg",
  license: "text",
  readme: "markdown",
  changelog: "markdown",
  "cargo.toml": "pkg",
  "cargo.lock": "lockfile",
  "package.json": "json",
  "tsconfig.json": "json",
  "jsconfig.json": "json",
  "tauri.conf.json": "config",
  ".gitignore": "git",
  ".gitattributes": "git",
  ".editorconfig": "config",
  ".env": "env",
  ".env.example": "env",
  ".bashrc": "script",
  ".zshrc": "script",
  ".profile": "script",
  ".bash_profile": "script",
  ".zprofile": "script",
  ".zshenv": "script",
  ".npmrc": "config",
  ".dockerignore": "container",
  ".prettierrc": "config",
  ".eslintrc": "config",
  ".babelrc": "config",
  "go.mod": "pkg",
  "go.sum": "pkg",
  "pom.xml": "pkg",
  "build.gradle": "pkg",
  "build.gradle.kts": "pkg",
  "requirements.txt": "pkg",
  "composer.json": "pkg",
  "pnpm-lock.yaml": "lockfile",
  "yarn.lock": "lockfile",
  "package-lock.json": "lockfile",
  "poetry.lock": "lockfile",
  "pipfile.lock": "lockfile",
  "gemfile.lock": "lockfile",
  "composer.lock": "lockfile",
  "npm-shrinkwrap.json": "lockfile",
  "npm-shrinkwrap.yaml": "lockfile",
  "serverless.yml": "cloud",
  "serverless.yaml": "cloud",
  "serverless.ts": "cloud",
  "cloudformation.yaml": "cloud",
  "tailwind.config.js": "frontend",
  "tailwind.config.ts": "frontend",
  "postcss.config.js": "frontend",
  "postcss.config.cjs": "frontend",
  "vite.config.js": "frontend",
  "vite.config.ts": "frontend",
  "webpack.config.js": "frontend",
  "webpack.config.ts": "frontend",
  "rollup.config.js": "frontend",
  "rollup.config.ts": "frontend",
  "next.config.js": "frontend",
  "next.config.mjs": "frontend",
  "nuxt.config.ts": "frontend",
  "svelte.config.js": "frontend",
  "astro.config.mjs": "frontend",
  "flake.nix": "iac",
  // 常见密钥文件名没有扩展名，不能靠后缀匹配。
  id_rsa: "key",
  id_dsa: "key",
  id_ecdsa: "key",
  id_ed25519: "key",
  authorized_keys: "key",
  known_hosts: "key",
  // 常见运维 / Linux 系统配置文件（无扩展名或专用名）
  "nginx.conf": "netcfg",
  "haproxy.cfg": "netcfg",
  caddyfile: "netcfg",
  "httpd.conf": "netcfg",
  "sshd_config": "secret",
  "ssh_config": "key",
  hosts: "netcfg",
  "resolv.conf": "netcfg",
  fstab: "config",
  crontab: "script",
  sudoers: "secret",
  passwd: "secret",
  shadow: "secret",
  ".htaccess": "netcfg",
  "robots.txt": "netcfg",
  "copying": "text",
  "security.md": "cert",
  "contributing.md": "markdown",
  "claude.md": "aimodel",
  "agents.md": "aimodel",
  "skill.md": "aimodel",
};

const DIR_KINDS: Record<string, string> = {
  ".git": "repo",
  node_modules: "modules",
  target: "builddir",
  build: "builddir",
  dist: "distdir",
  out: "builddir",
  ".next": "builddir",
  ".nuxt": "builddir",
  ".output": "builddir",
  src: "srcdir",
  app: "srcdir",
  crates: "srcdir",
  packages: "srcdir",
  pkg: "srcdir",
  internal: "srcdir",
  components: "srcdir",
  tests: "testdir",
  test: "testdir",
  "__tests__": "testdir",
  spec: "testdir",
  docs: "docsdir",
  doc: "docsdir",
  ".github": "github",
  ".gitlab": "repo",
  vendor: "vendordir",
  ".venv": "modules",
  venv: "modules",
  __pycache__: "modules",
  ".idea": "configdir",
  ".vscode": "configdir",
  // 运维 / 系统 / 安全 / 云 / AI 常用目录
  ".ssh": "sshdir",
  ".docker": "dockerdir",
  docker: "dockerdir",
  ".kube": "dockerdir",
  k8s: "dockerdir",
  kubernetes: "dockerdir",
  helm: "dockerdir",
  ".aws": "clouddir",
  ".aliyun": "clouddir",
  ".azure": "clouddir",
  ".gcloud": "clouddir",
  ".terraform": "clouddir",
  ".config": "configdir",
  config: "configdir",
  configs: "configdir",
  conf: "configdir",
  etc: "configdir",
  "conf.d": "configdir",
  "sites-enabled": "configdir",
  "sites-available": "configdir",
  logs: "logdir",
  log: "logdir",
  audit: "logdir",
  data: "datadir",
  db: "datadir",
  database: "datadir",
  databases: "datadir",
  sql: "datadir",
  migrations: "datadir",
  storage: "datadir",
  bin: "bindir",
  sbin: "bindir",
  scripts: "bindir",
  tools: "bindir",
  cmd: "bindir",
  cli: "bindir",
  assets: "assetsdir",
  images: "assetsdir",
  img: "assetsdir",
  icons: "assetsdir",
  media: "assetsdir",
  static: "assetsdir",
  public: "assetsdir",
  pictures: "assetsdir",
  photos: "assetsdir",
  downloads: "downloadsdir",
  download: "downloadsdir",
  desktop: "homedir",
  home: "homedir",
  users: "homedir",
  root: "homedir",
  certs: "securitydir",
  ssl: "securitydir",
  tls: "securitydir",
  keys: "securitydir",
  secrets: "securitydir",
  vault: "securitydir",
  pki: "securitydir",
  backup: "backupdir",
  backups: "backupdir",
  archive: "backupdir",
  archives: "backupdir",
  snapshots: "backupdir",
  tmp: "tmpdir",
  temp: "tmpdir",
  cache: "tmpdir",
  ".cache": "tmpdir",
  "$recycle.bin": "tmpdir",
  proc: "sysdir",
  sys: "sysdir",
  dev: "sysdir",
  run: "sysdir",
  boot: "sysdir",
  mnt: "sysdir",
  srv: "sysdir",
  opt: "sysdir",
  usr: "sysdir",
  var: "sysdir",
  lib: "sysdir",
  lib64: "sysdir",
  windows: "sysdir",
  system32: "sysdir",
  "program files": "sysdir",
  "program files (x86)": "sysdir",
  ".claude": "aidir",
  ".codex": "aidir",
  ".cursor": "aidir",
  ".gemini": "aidir",
  ".agents": "aidir",
  ".antigravity": "aidir",
  ".antigravity_tools": "aidir",
  ".antigravity_cockpit": "aidir",
  ".ollama": "aidir",
  models: "aidir",
  llm: "aidir",
};

/// 后缀必须位于点号边界：`notes` 不能因为以 `ts` 结尾被当成 TypeScript，
/// `id_rsa` 也不能因为以 `a` 结尾被当成静态库。复合后缀（`d.ts`、`tar.gz`）
/// 同样要求其起点前是点号（或整个文件名就是该后缀）。
function matchesSuffix(name: string, suffix: string): boolean {
  if (!name.endsWith(suffix)) return false;
  const start = name.length - suffix.length;
  return start === 0 || name[start - 1] === ".";
}

/** 根据文件名（含扩展名）判定类型分组；返回 `KINDS` 的键。 */
export function classifyFile(name: string, isDir: boolean): string {
  const lower = name.toLowerCase();
  if (isDir) {
    // Windows 磁盘盘符（如 C:\ / D:\ / E:）使用专用磁盘图标
    if (/^[a-z]:[\\/]?$/.test(lower)) return "drive";
    if (DIR_KINDS[lower]) return DIR_KINDS[lower];
    if (lower.endsWith(".xcodeproj") || lower.endsWith(".xcworkspace")) return "mobile";
    return "dir";
  }
  if (SPECIAL_NAMES[lower]) return SPECIAL_NAMES[lower];

  // 带后缀的约定名 / dotfile：优先于普通扩展名。
  if (lower.startsWith("dockerfile") || lower.startsWith("containerfile")) return "container";
  if (lower.startsWith("docker-compose.") || lower.startsWith("compose.")) return "container";
  if (lower.startsWith(".env")) return "env";
  if (lower.startsWith("vite.config.") || lower.startsWith("webpack.config.")) return "frontend";
  if (lower.startsWith("rollup.config.") || lower.startsWith("next.config.")) return "frontend";
  if (lower.startsWith("tailwind.config.") || lower.startsWith("postcss.config.")) return "frontend";
  if (lower.startsWith("tsconfig.") && lower.endsWith(".json")) return "config";
  if (lower.startsWith("requirements") && lower.endsWith(".txt")) return "pkg";

  for (const [suffix, kind] of SUFFIX_RULES) {
    if (matchesSuffix(lower, suffix)) return kind;
  }
  return "file";
}
