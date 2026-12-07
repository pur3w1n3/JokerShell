// CDP 驱动真实 GUI 交互验证(JokerShell debug + WebView2 remote debugging)。
// 全程真实 DOM 事件:表单填写 → 连接 → 终端右键 → 菜单 → 服务端修改弹窗 →
// 两段确认执行 → toast 文本与 4s 消失测量。
// 用法:node scripts/gui_interact_check.mjs <cdp-port> <ssh-port>

const CDP_PORT = parseInt(process.argv[2] || "9223", 10);
const SSH_PORT = parseInt(process.argv[3] || "2222", 10);
const WS_URL = `http://127.0.0.1:${CDP_PORT}`;

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function findPageWs() {
  for (let i = 0; i < 30; i++) {
    try {
      const list = await (await fetch(`${WS_URL}/json`)).json();
      const page = list.find((p) => p.type === "page");
      if (page && page.webSocketDebuggerUrl) return page.webSocketDebuggerUrl;
    } catch {}
    await sleep(500);
  }
  throw new Error("CDP 页面未就绪(30s)");
}

function makeCdp(wsUrl) {
  const ws = new WebSocket(wsUrl);
  let seq = 0;
  const pending = new Map();
  const events = [];
  ws.addEventListener("message", (ev) => {
    const msg = JSON.parse(ev.data);
    if (msg.id && pending.has(msg.id)) {
      pending.get(msg.id)(msg);
      pending.delete(msg.id);
    } else if (msg.method) {
      events.push(msg);
    }
  });
  const ready = new Promise((res) => ws.addEventListener("open", res, { once: true }));
  return {
    ready,
    call(method, params = {}) {
      const id = ++seq;
      return new Promise((res) => {
        pending.set(id, res);
        ws.send(JSON.stringify({ id, method, params }));
      });
    },
    async eval(expression) {
      const r = await this.call("Runtime.evaluate", {
        expression,
        returnByValue: true,
        awaitPromise: true,
      });
      if (r.result?.exceptionDetails) {
        throw new Error("eval 异常: " + JSON.stringify(r.result.exceptionDetails).slice(0, 400));
      }
      const v = r.result?.result;
      return v?.type === "undefined" ? undefined : v?.value;
    },
  };
}

// React 受控输入赋值(触发原生 setter + input 事件,React 才会接受)。
const setInput = (sel, value) => `(() => {
  const el = document.querySelector(${JSON.stringify(sel)});
  if (!el) throw new Error("输入框未找到: " + ${JSON.stringify(sel)});
  const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value").set;
  setter.call(el, ${JSON.stringify(value)});
  el.dispatchEvent(new Event("input", { bubbles: true }));
  return true;
})()`;

const clickSel = (sel, which = "click") => `(() => {
  const el = document.querySelector(${JSON.stringify(sel)});
  if (!el) throw new Error("元素未找到: " + ${JSON.stringify(sel)});
  el.dispatchEvent(new MouseEvent(${JSON.stringify(which)}, { bubbles: true }));
  return true;
})()`;

// 在终端区域派发 contextmenu(真实右键)。
const ctxMenu = (sel) => `(() => {
  const el = document.querySelector(${JSON.stringify(sel)});
  if (!el) return "no-terminal";
  el.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 300, clientY: 300 }));
  return true;
})()`;

const waitFor = async (cdp, expr, timeout = 15000, step = 300) => {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    const v = await cdp.eval(`Boolean(${expr})`).catch(() => false);
    if (v) return true;
    await sleep(step);
  }
  return false;
};

async function main() {
  const wsUrl = await findPageWs();
  console.log("[gui] CDP 已连接");
  const cdp = makeCdp(wsUrl);
  await cdp.ready;

  // ── 0. 最短路径:已有连接卡片直接连接(上次验证保存的 profile) ────────
  const directCard = await cdp
    .eval(`(() => {
      // 若在工作区,先返回连接管理(title 定位,不依赖文本渲染)。
      const back=[...document.querySelectorAll('button')].find(b=>(b.title||'').includes('返回连接管理'));
      if(back){ back.dispatchEvent(new MouseEvent('click',{bubbles:true})); }
      return Boolean(back);
    })()`)
    .catch(() => false);
  if (directCard) {
    console.log("[gui] 工作区 → 返回连接管理");
    await sleep(800);
  }
  const connectExisting = await cdp
    .eval(`(() => {
      const btns=[...document.querySelectorAll('button')].filter(b=>(b.textContent||'').trim()==='连接');
      if(!btns.length) return false;
      btns[btns.length-1].dispatchEvent(new MouseEvent('click',{bubbles:true}));
      return true;
    })()`)
    .catch(() => false);
  if (connectExisting) {
    console.log("[gui] 已有连接卡片 → 点击连接");
  }

  // ── 1. 新建 SSH 连接(真实表单;仅当没有现成卡片时) ────────────────────────
  // 顶部工具栏「新建连接」按钮:用 title/文本找。
  let hasNew = false;
  if (!connectExisting) {
    hasNew = await cdp
      .eval(`Boolean([...document.querySelectorAll('button')].find(b => (b.textContent||'').includes('新建连接') || (b.title||'').includes('新建连接')))`)
      .catch(() => false);
  }
  if (!hasNew && !connectExisting) {
    console.log("[gui] 未找到「新建连接」入口,可能已在工作区;尝试返回连接管理页…");
    await cdp
      .eval(`(() => { const b=[...document.querySelectorAll('button')].find(x=>(x.textContent||'').includes('返回连接管理')); if(b){b.click(); return true;} return false; })()`)
      .catch(() => undefined);
    await sleep(600);
  }
  await cdp.eval(`(() => { const b=[...document.querySelectorAll('button')].find(x=>(x.textContent||'').includes('新建连接')||(x.title||'').includes('新建连接')); if(!b) throw new Error('新建连接按钮未找到'); b.click(); return true; })()`);
  const dialogOpen = await waitFor(cdp, `document.querySelector('input[placeholder*="主机"],input[placeholder*="地址"],input') && document.body.textContent.includes('SSH')`, 8000);
  console.log("[gui] 对话框打开:", dialogOpen);
  if (!dialogOpen) throw new Error("新建连接对话框未打开");

  // 协议分段选 SSH。
  await cdp.eval(`(() => { const b=[...document.querySelectorAll('button,label,div,span')].find(x=>/^SSH$/.test((x.textContent||'').trim())); if(b){b.click(); return 'ssh-seg';} return 'maybe-default'; })()`);

  // 表单字段按 placeholder 概率定位:主机/端口/用户名/密码。
  const fields = await cdp.eval(`(() => {
    const ins=[...document.querySelectorAll('input')];
    const find=(kw)=>ins.find(i=>((i.placeholder||'')+(i.name||'')+(i.previousElementSibling?.textContent||'')).toLowerCase().includes(kw));
    return { host: find('主机')||ins[1], port: find('端口'), user: find('用户名'), pass: find('密码') };
  })()`);
  console.log("[gui] 表单字段:", JSON.stringify(fields));

  // 全部输入框 placeholder(type=placeholder, file 为 'file',checkbox 为 'checkbox')。
  const allInputs = await cdp.eval(
    `[...document.querySelectorAll('input')].map(i=>i.placeholder||i.type||'?')`,
  );
  console.log("[gui] 全部输入框:", JSON.stringify(allInputs));
  // 按实际 placeholder 值定位(跳过背景搜索框与 file input,它们不是表单字段)。
  const idxOfExact = (v) => allInputs.findIndex((x) => x === v);
  const idxOfKw = (kw) => allInputs.findIndex((x) => (x || "").includes(kw));
  let hi = idxOfExact("192.168.1.10"); if (hi < 0) hi = idxOfKw("主机"); if (hi < 0) hi = idxOfKw("地址");
  let pi = idxOfExact("22"); if (pi < 0) pi = idxOfKw("端口");
  let ui = idxOfExact("root"); if (ui < 0) ui = idxOfKw("用户名");
  let si = idxOfKw("明文仅加密存入凭证后端"); if (si < 0) si = idxOfKw("密码");
  if (hi < 0 || pi < 0 || ui < 0 || si < 0) {
    throw new Error("表单字段定位失败: " + JSON.stringify({ hi, pi, ui, si, allInputs }));
  }
  const set = async (idx, val) => {
    const expr = `(() => {
      const el = [...document.querySelectorAll('input')][${idx}];
      if (!el || el.type === 'file') throw new Error('字段错位 idx=${idx}');
      const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set;
      setter.call(el, ${JSON.stringify(val)});
      el.dispatchEvent(new Event('input', { bubbles: true }));
      return true;
    })()`;
    await cdp.eval(expr);
  };
  console.log(`[gui] 填写 host=${hi} port=${pi} user=${ui} pass=${si}`);
  await set(hi, "127.0.0.1");
  await set(pi, String(SSH_PORT));
  await set(ui, "testuser");
  await set(si, "testpass");

  // 保存并连接。
  const connected = await cdp
    .eval(`(() => { const b=[...document.querySelectorAll('button')].find(x=>(x.textContent||'').includes('保存并连接')); if(b){b.click(); return true;} const b2=[...document.querySelectorAll('button')].find(x=>(x.textContent||'').includes('连接')); if(b2){b2.click(); return 'plain-connect';} throw new Error('连接按钮未找到'); })()`);
  console.log("[gui] 点击连接:", connected);

  // ── 2. 等待工作区 + 终端就绪 ────────────────────────────────────────────
  const termOk = await waitFor(
    cdp,
    `document.querySelector('.xterm') || document.querySelector('[class*="term"] canvas, .terminal')`,
    20000,
  );
  console.log("[gui] 终端就绪:", termOk);
  if (!termOk) throw new Error("终端未出现(连接失败?)");
  // 等 shell 输出(提示符)。
  await sleep(2500);

  // ── 3. 真实右键 → 菜单 →「服务端修改」 ─────────────────────────────────
  const ctxOk = await cdp.eval(ctxMenu(".xterm-screen, .xterm, [class*='terminal'] > div"));
  console.log("[gui] 终端右键事件:", ctxOk);
  const menuOk = await waitFor(
    cdp,
    `[...document.querySelectorAll('div,li,button')].some(e => (e.textContent||'').includes('服务端修改'))`,
    6000,
  );
  console.log("[gui] 右键菜单出现(含服务端修改项):", menuOk);
  if (!menuOk) throw new Error("右键菜单未出现或无「服务端修改」项");

  // 精确点击:找文本匹配的最内层元素,再 closest 到真正带 onClick 的可点节点——
  // 直接 find 可能命中外层容器(其 click 不冒泡到子项 handler)。
  await cdp.eval(`(() => {
    const els=[...document.querySelectorAll('button,li,span,div')].filter(x=>(x.textContent||'').trim().startsWith('服务端修改（登录审计面）'));
    if(!els.length) throw new Error('菜单项未找到');
    // 取 DOM 深度最大的(叶子)。
    const leaf = els.reduce((a,b)=>(a.compareDocumentPosition(b)&Node.DOCUMENT_POSITION_CONTAINED_BY?b:a));
    const target = leaf.closest('button,[role="menuitem"],li') || leaf;
    target.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true }));
    return true;
  })()`);
  const dialog2 = await waitFor(
    cdp,
    `document.body.textContent.includes('直接修改目标登录审计面')`,
    8000,
  );
  console.log("[gui] 服务端修改弹窗打开:", dialog2);
  if (!dialog2) throw new Error("服务端修改弹窗未打开");

  // 等查询填充(容器降级状态)。
  const statusShown = await waitFor(
    cdp,
    `document.body.textContent.includes('身份：uid=') || document.body.textContent.includes('查询失败')`,
    15000,
  );
  console.log("[gui] 审计面状态已加载:", statusShown);
  const statusText = await cdp.eval(`document.body.textContent.includes('查询失败') ? 'LOAD-FAIL' : 'LOADED'`);
  console.log("[gui] 状态加载结果:", statusText);

  // ── 4. 两段确认执行 disable_lastlog ────────────────────────────────────
  const btnText = (t) => `(() => { const b=[...document.querySelectorAll('button')].find(x=>(x.textContent||'').trim()==='${t}'); if(!b) throw new Error('按钮未找到: ${t}'); b.click(); return true; })()`;
  // 第一次点击 → 「确认执行?」;3 秒内再点。
  await cdp.eval(btnText("注释 pam_lastlog")).catch(async (e) => {
    // 按钮可能 disabled(容器无 pam_lastlog 行 → lastlogActive=false)。
    const dis = await cdp.eval(`[...document.querySelectorAll('button')].find(x=>(x.textContent||'').includes('注释 pam_lastlog'))?.disabled`);
    if (dis) console.log("[gui] 注释按钮 disabled(目标无 pam_lastlog 行,符合预期降级)");
    else throw e;
  });
  const confirming = await cdp.eval(
    `Boolean([...document.querySelectorAll('button')].find(x=>(x.textContent||'').includes('确认执行？')))`,
  );
  console.log("[gui] 两段确认状态出现:", confirming);
  if (!confirming) {
    // 按钮可能 disabled(目标无 pam_lastlog 行 = 已是目标状态)或按钮点击被吞:
    // 区分并如实报告。
    const disabled = await cdp.eval(
      `(() => { const b=[...document.querySelectorAll('button')].find(x=>(x.textContent||'').includes('注释 pam_lastlog')); return b ? { disabled: b.disabled, exists: true } : { exists: false }; })()`,
    );
    console.log("[gui] 注释按钮状态:", JSON.stringify(disabled));
    if (disabled?.exists && disabled.disabled) {
      console.log("[gui] 目标无 pam_lastlog 行,按钮按设计禁用(降级正确)");
    } else {
      throw new Error("确认状态未出现且按钮未禁用——交互异常");
    }
  }
  if (confirming) {
    await cdp.eval(btnText("确认执行？"));
    const toastAppeared = await waitFor(
      cdp,
      `[...document.querySelectorAll('div')].some(e => (e.textContent||'').includes('注释 pam_lastlog') && (e.textContent||'').includes('成功')) || document.body.textContent.includes('未完全生效') || document.body.textContent.includes('回读验证')`,
      12000,
    );
    console.log("[gui] 动作执行 toast 出现:", toastAppeared);
  }

  // ── 5. toast 4s 消失测量 ────────────────────────────────────────────────
  const toastText = await cdp.eval(
    `(() => { const host=document.querySelector('.fixed.right-4, [class*="fixed"][class*="right-4"]'); const toasts=[...(host?host.children:[])]; const t=toasts[toasts.length-1]; return t? t.textContent : null; })()`,
  );
  console.log("[gui] 当前 toast:", JSON.stringify(toastText && toastText.slice(0, 80)));
  if (toastText) {
    const t0 = Date.now();
    const gone = await waitFor(
      cdp,
      `![...document.querySelectorAll('div')].some(e=>(e.textContent||'').includes(${JSON.stringify(toastText.slice(0, 24))}) && e.className.includes('shadow-xl'))`,
      8000,
      200,
    );
    console.log(`[gui] toast 消失: ${gone}, 耗时 ${((Date.now() - t0) / 1000).toFixed(1)}s(修复后 error≈4s)`);
  }

  // ── 6. 审计留档回读(无条件落盘) ────────────────────────────────────────
  const audit = await cdp.eval(`window.__JSH_NO_DIRECT__ ?? 'skip'`).catch(() => "skip");
  console.log("[gui] 审计留档由外部脚本检查 data/logs(见主流程)");

  console.log("GUI_INTERACT_DONE");
  process.exit(0);
}

main().catch((e) => {
  console.error("[gui] FAIL:", e.message);
  process.exit(1);
});
