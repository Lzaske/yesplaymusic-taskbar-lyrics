// 任务栏歌词（Taskbar Lyrics）桥接插件
// 职责：拉起内嵌渲染端 -> 通过本机回环 HTTP 推送播放页歌词/播放状态/用户设置。
// 不做任何歌词解析、不联网（仅 127.0.0.1）、不缓存歌词内容。

const HTTP = "http://127.0.0.1:47823/lyrics";

let proc = null; // host.spawn 返回的渲染端进程
let procDead = false; // 渲染端退出过（区分“没启动”和“崩了”）
let linked = false; // 渲染端 HTTP 可达
let lastCfg = "";
let spawnTries = 0;
let retryTimer = null;
let started = false;

function readCfg() {
  return {
    screen: host.setting("screen"),
    side: host.setting("side"),
    textAlign: host.setting("textAlign"),
    mode: host.setting("mode"),
    translation: host.setting("translation"),
    fontSize: host.setting("fontSize"),
    empty: host.setting("empty"),
    fontFamily: host.setting("fontFamily"),
    fontCustom: host.setting("fontCustom"),
    colorMode: host.setting("colorMode"),
    colorValue: host.setting("colorValue"),
  };
}

async function ensureProc() {
  if (proc) return true;
  if (spawnTries >= 3) return false;
  spawnTries++;
  try {
    // 相对插件目录的路径，已在 permissions.process 声明
    // 渲染端会自己通过进程快照监控派生它的播放器进程，播放器退出时歌词窗随之退出
    proc = await host.spawn("renderer/lyric-relay.exe", []);
    lastCfg = ""; // 新进程是空配置，强制重推一次设置
  } catch (e) {
    proc = null;
    host.ui.toast("渲染端启动失败：请在插件菜单勾选「允许运行本机程序」后重新加载");
    return false;
  }
  proc
    .wait()
    .then(() => {
      proc = null;
      procDead = true;
      linked = false;
      ensureRetry();
    })
    .catch(() => {});
  // 渲染端启动后第一行 stdout 是屏幕列表，用于提示用户填「屏幕序号」。
  // 只读一次，避免管道读阻塞写。
  proc
    .readLine()
    .then((line) => {
      if (line && line.startsWith("MONITORS ")) {
        host.ui.toast("屏幕序号：" + line.slice(9));
      }
    })
    .catch(() => {});
  return true;
}

async function send(obj) {
  try {
    const r = await fetch(HTTP, { method: "POST", body: JSON.stringify(obj) + "\n" });
    if (!r.ok) throw new Error("http " + r.status);
    if (!linked) {
      linked = true;
      host.ui.toast("任务栏歌词已连接渲染端");
    }
    return true;
  } catch (e) {
    if (linked) {
      linked = false;
      ensureRetry();
    }
    return false;
  }
}

async function sendCfg() {
  const c = readCfg();
  const s = JSON.stringify(c);
  if (s !== lastCfg) {
    lastCfg = s;
    await send({ type: "config", ...c });
  }
}

async function pump() {
  if (!(await ensureProc())) return false;
  await sendCfg();
  try {
    const lyr = await host.player.lyrics();
    await send({ type: "lyrics", ...lyr });
  } catch (e) {}
  try {
    const st = await host.player.current();
    await send({ type: "state", ...st });
  } catch (e) {}
  return linked;
}

function ensureRetry() {
  if (retryTimer != null) return;
  retryTimer = setInterval(async () => {
    if (linked) {
      clearInterval(retryTimer);
      retryTimer = null;
      return;
    }
    // 渲染端崩过就重置尝试次数，允许再拉起
    if (procDead) {
      procDead = false;
      spawnTries = 0;
    }
    await pump();
  }, 3000);
}

// 歌词加载完成 / 换歌 / 换源时触发（每次变化最多一次）。
export async function lyricsChanged(snapshot) {
  await sendCfg();
  await send({ type: "lyrics", ...snapshot });
}

// 播放状态变化：换歌、播放/暂停、拖进度、停止。
// 不直接转发事件参数，而是取 host.player.current() 快照，带上 updatedAt 供渲染端估算进度。
export async function playback() {
  await sendCfg();
  try {
    const st = await host.player.current();
    await send({ type: "state", ...st });
  } catch (e) {}
}

// 插件加载即启动链路（顶层不做网络请求，放进 setTimeout）。
setTimeout(async () => {
  if (started) return;
  started = true;
  const ok = await pump();
  if (!ok) ensureRetry();
}, 200);

// 设置项轮询：用户在设置弹窗改值后 2 秒内同步到渲染端。
setInterval(() => {
  sendCfg().catch(() => {});
}, 2000);
