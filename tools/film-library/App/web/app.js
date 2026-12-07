"use strict";

const $ = id => document.getElementById(id);
const state = { view: "search", status: null, info: null, limit: 12, request: null, preview: null };
const dialog = $("preview");
const video = $("preview-video");
let toastTimer;

async function api(path, options) {
  const response = await fetch(path, options);
  const payload = await response.json();
  if (!response.ok) throw new Error(payload.error || "素材库请求失败");
  return payload;
}

function element(tag, value, style) {
  const node = document.createElement(tag);
  if (value) node.textContent = value;
  if (style) node.className = style;
  return node;
}

function notify(message) {
  $("toast").textContent = message;
  $("toast").hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { $("toast").hidden = true; }, 3300);
}

async function copy(text) {
  if (!text) return;
  try {
    await navigator.clipboard.writeText(text);
    notify("已复制");
  } catch {
    notify("浏览器未允许复制，请手动选中文字");
  }
}

async function openFilms() {
  try {
    await api("/api/local/open-films", { method: "POST" });
  } catch (error) {
    notify(error.message);
  }
}

function go(view) {
  state.view = view;
  for (const id of ["search", "films", "connect"]) {
    $("view-" + id).hidden = id !== view;
    const button = document.querySelector("[data-view='" + id + "']");
    if (id === view) button.setAttribute("aria-current", "page");
    else button.removeAttribute("aria-current");
  }
}

function empty(title, message, action, label) {
  const card = element("div", "", "empty");
  card.append(element("h2", title), element("p", message));
  if (action) {
    const button = element("button", label, "secondary");
    button.addEventListener("click", action);
    card.append(button);
  }
  return card;
}

function addTags(node, tags) {
  node.replaceChildren(...tags.map(tag => element("span", tag)));
}

function timecode(seconds) {
  const total = Math.round(seconds * 1000);
  const minutes = Math.floor(total / 60000);
  const h = String(Math.floor(minutes / 60)).padStart(2, "0");
  const m = String(minutes % 60).padStart(2, "0");
  const s = String(Math.floor(total / 1000) % 60).padStart(2, "0");
  const ms = String(total % 1000).padStart(3, "0");
  return h + ":" + m + ":" + s + "." + ms;
}

function showPreview(shot) {
  state.preview = shot;
  $("preview-title").textContent = shot.film;
  $("preview-number").textContent = "镜头 " + String(shot.number).padStart(3, "0");
  $("preview-time").textContent = timecode(shot.start) + " – " + timecode(shot.end);
  $("preview-duration").textContent = shot.duration.toFixed(1) + " 秒" +
    (shot.duration > 12 ? " · 预览中间 12 秒" : "");
  $("preview-description").textContent = shot.description;
  $("preview-dialogue").hidden = !shot.dialogue;
  $("preview-dialogue").textContent = shot.dialogue;
  addTags($("preview-tags"), shot.tags);
  $("download-clip").href = shot.download_url;
  $("download-clip").textContent = shot.duration > 120 ? "下载前 120 秒" : "下载片段";
  video.poster = shot.thumbnail_url;
  video.src = shot.clip_url;
  $("preview-casting").open = false;
  $("face-options").replaceChildren();
  $("cast-submit").disabled = true;
  $("cast-project").value = $("casting-project").value;
  $("cast-role").value = $("casting-role").value;
  $("cast-label").value = "";
  dialog.showModal();
}

async function loadRoles(selected = "") {
  const project = $("casting-project").value.trim();
  localStorage.setItem("film-library-project", project);
  const field = $("casting-role");
  field.replaceChildren(new Option("所有角色", ""));
  if (!project) {
    localStorage.removeItem("film-library-role");
    return;
  }
  try {
    const result = await api("/api/casting?" + new URLSearchParams({project}));
    if ($("casting-project").value.trim() !== project) return;
    field.append(...result.roles.map(item => new Option(
      item.label ? item.role + " · " + item.label : item.role, item.role
    )));
    if (result.roles.some(item => item.role === selected)) field.value = selected;
    localStorage.setItem("film-library-role", field.value);
  } catch (error) {
    notify(error.message);
  }
}

async function loadFaces() {
  const shot = state.preview;
  if (!$("preview-casting").open || !shot) return;
  const options = $("face-options");
  const status = $("face-status");
  options.replaceChildren();
  status.textContent = "正在读取人脸…";
  $("cast-submit").disabled = true;
  try {
    const result = await api("/api/shots/" + encodeURIComponent(shot.id));
    if (state.preview !== shot || !dialog.open || !$("preview-casting").open) return;
    status.textContent = result.faces.length ? "选择要固定给这个角色的人脸。" : result.faces_indexed
      ? "这个镜头里没有找到清晰人脸。" : "这个镜头的人脸正在索引，稍后重新展开。";
    options.replaceChildren(...result.faces.map((face, index) => {
      const label = element("label", "", "face-option");
      const input = element("input");
      input.type = "radio";
      input.name = "face";
      input.value = face.id;
      input.required = true;
      input.setAttribute("aria-label", "人脸 " + (index + 1));
      input.addEventListener("change", () => { $("cast-submit").disabled = false; });
      const image = element("img");
      image.src = face.thumbnail_url;
      image.alt = "";
      label.append(input, image, element("span", "人脸 " + (index + 1)));
      return label;
    }));
  } catch (error) {
    if (state.preview === shot) status.textContent = error.message;
  }
}

async function saveCast(event) {
  event.preventDefault();
  const form = event.currentTarget;
  const project = $("cast-project").value.trim();
  const role = $("cast-role").value.trim();
  const faceId = new FormData(form).get("face");
  if (!faceId) return;
  $("cast-submit").disabled = true;
  try {
    const binding = await api("/api/casting", {
      method: "POST",
      headers: {"Content-Type": "application/json"},
      body: JSON.stringify({project, role, face_id: faceId, label: $("cast-label").value.trim()})
    });
    $("face-status").textContent = "已绑定 " + binding.role;
    $("casting-project").value = project;
    await loadRoles(binding.role);
    findShots();
  } catch (error) {
    $("face-status").textContent = error.message;
  } finally {
    $("cast-submit").disabled = false;
  }
}

function shotCard(shot) {
  const card = $("card").content.firstElementChild.cloneNode(true);
  const image = card.querySelector("img");
  image.src = shot.thumbnail_url;
  card.querySelector(".duration").textContent = shot.duration.toFixed(1) + "s";
  card.querySelector(".film-name").textContent = shot.film + " · " + timecode(shot.start).slice(0, 8);
  card.querySelector(".caption").textContent = shot.description;
  addTags(card.querySelector(".tags"), shot.tags.slice(0, 4));
  card.addEventListener("click", () => showPreview(shot));
  return card;
}

async function findShots(reset = true) {
  if (reset) state.limit = 12;
  if (state.request) state.request.abort();
  const controller = new AbortController();
  state.request = controller;
  const query = $("query").value.trim();
  const film = $("film-filter").value;
  const [min, max] = ($("duration-filter").value || "0,0").split(",");
  const search = new URLSearchParams({ q: query, film, min_seconds: min, max_seconds: max, limit: state.limit });
  const role = $("casting-role").value;
  if (role) {
    search.set("project", $("casting-project").value.trim());
    search.set("role", role);
  }
  $("result-title").textContent = query ? "搜索结果" : "库内镜头";
  $("result-count").textContent = "正在检索…";
  $("show-more").hidden = true;
  try {
    const result = await api("/api/search?" + search, { signal: controller.signal });
    if (state.request !== controller) return;
    $("result-count").textContent = result.count ? "已显示 " + result.count + " 个镜头" : "0 个镜头";
    if (!result.count && !state.status?.shot_count) {
      if (state.status?.active) {
        $("results").replaceChildren(empty("正在分析影片", "完成后，这里会自动显示可预览的镜头。",
          () => go("films"), "查看入库进度"));
      } else if (state.status?.failed) {
        $("results").replaceChildren(empty("有影片需要重试", "在影片页查看处理状态，并重试失败的任务。",
          () => go("films"), "查看入库记录"));
      } else {
        $("results").replaceChildren(empty("把第一部电影放进来",
          "影片入库后，关键帧和可预览的片段会出现在这里。", openFilms, "打开影片文件夹"));
      }
    } else if (!result.count) {
      $("results").replaceChildren(empty("没有找到镜头", role
        ? "当前筛选下没有找到符合该角色人脸的镜头。" : "换个画面描述，或者放宽影片和时长筛选。"));
    } else {
      $("results").replaceChildren(...result.shots.map(shotCard));
      $("show-more").hidden = result.count < state.limit || state.limit >= 60;
    }
  } catch (error) {
    if (error.name === "AbortError") return;
    $("result-count").textContent = "检索暂时不可用";
    $("results").replaceChildren(empty("搜索失败", error.message, () => findShots(), "重试"));
  }
}

function filmRow(film) {
  const row = element("article", "", "film-row");
  const name = element("div");
  name.append(element("h3", film.title), element("p", film.error || film.path, film.error ? "failure" : ""));
  const status = element("div", "", "film-progress");
  status.append(element("div", film.total ? film.phase + " · " + film.done + "/" + film.total + " 镜头" : film.phase));
  if (film.status === "working" && film.total) {
    const bar = element("progress");
    bar.max = film.total;
    bar.value = film.done;
    bar.setAttribute("aria-label", "镜头分析进度");
    status.append(bar);
  }
  const action = element("div");
  if (film.status === "ready" || film.status === "failed") {
    const button = element("button", film.status === "ready" ? "浏览镜头" : "重试", "secondary");
    button.addEventListener("click", async () => {
      if (film.status === "ready") {
        $("query").value = "";
        $("duration-filter").value = "";
        $("film-filter").value = film.id;
        go("search");
        await findShots();
      } else {
        try {
          await api("/api/local/retry/" + film.id, { method: "POST" });
          await refresh();
        } catch (error) {
          notify(error.message);
        }
      }
    });
    action.append(button);
  }
  row.append(name, status, action);
  return row;
}

async function refresh() {
  try {
    const latest = await api("/api/status");
    const previous = state.status;
    state.status = latest;
    $("service-state").textContent = latest.active ? "正在入库" : "本地运行";
    document.querySelector(".online").classList.remove("offline");
    $("active-badge").hidden = !latest.active;
    $("active-badge").textContent = latest.active || "";
    $("metric-films").textContent = latest.film_count;
    $("metric-shots").textContent = latest.shot_count;
    $("metric-active").textContent = latest.active;
    const ready = latest.films.filter(film => film.status === "ready");
    const selected = $("film-filter").value;
    $("film-filter").replaceChildren(new Option("全部影片", ""),
      ...ready.map(film => new Option(film.title, film.id)));
    if (ready.some(film => film.id === selected)) $("film-filter").value = selected;
    $("film-list").replaceChildren(...(latest.films.length ? latest.films.map(filmRow) :
      [empty("等待影片", "把电影复制到影片文件夹，处理进度会显示在这里。")]));
    if (!previous || previous.shot_count !== latest.shot_count || previous.film_count !== latest.film_count ||
        (!latest.shot_count && (previous.active !== latest.active || previous.failed !== latest.failed))) {
      await findShots(false);
    }
  } catch {
    $("service-state").textContent = "连接断开";
    document.querySelector(".online").classList.add("offline");
  }
}

async function connectionInfo() {
  try {
    state.info = await api("/api/local/info");
    $("inbox-path").textContent = state.info.films;
    $("install-path").textContent = state.info.home;
    $("api-local").textContent = state.info.api_base + "/api/search?q=" + encodeURIComponent("夜晚");
    $("api-lan").textContent = state.info.lan[0] || "未检测到局域网地址";
  } catch (error) {
    notify(error.message);
  }
}

document.querySelectorAll("[data-view]").forEach(button => button.addEventListener("click", () => go(button.dataset.view)));
document.querySelector(".brand").addEventListener("click", event => { event.preventDefault(); go("search"); });
document.querySelectorAll("[data-example]").forEach(button => button.addEventListener("click", () => {
  $("query").value = button.dataset.example;
  findShots();
}));
document.querySelectorAll("[data-open-films]").forEach(button => button.addEventListener("click", openFilms));
document.querySelectorAll("[data-copy]").forEach(button => button.addEventListener("click", () => {
  copy($(button.dataset.copy).textContent);
}));
$("search-form").addEventListener("submit", event => { event.preventDefault(); findShots(); });
$("film-filter").addEventListener("change", () => findShots());
$("casting-project").addEventListener("change", async () => { await loadRoles(); findShots(); });
$("casting-role").addEventListener("change", () => {
  localStorage.setItem("film-library-role", $("casting-role").value);
  findShots();
});
$("preview-casting").addEventListener("toggle", loadFaces);
$("cast-form").addEventListener("submit", saveCast);
$("duration-filter").addEventListener("change", () => findShots());
$("show-more").addEventListener("click", () => { state.limit = Math.min(state.limit + 12, 60); findShots(false); });
$("copy-key").addEventListener("click", () => copy(state.info?.api_key));
$("copy-mcp").addEventListener("click", () => {
  if (!state.info) return;
  copy(JSON.stringify({mcpServers: {film_library: {
    command: state.info.home + "\\Runtime\\Python\\python.exe",
    args: [state.info.home + "\\App\\mcp_bridge.py"]
  }}}, null, 2));
});
dialog.querySelector(".close").addEventListener("click", () => dialog.close());
dialog.addEventListener("click", event => { if (event.target === dialog) dialog.close(); });
dialog.addEventListener("close", () => { video.pause(); video.removeAttribute("src"); video.load(); });
video.addEventListener("error", () => { if (dialog.open) notify("片段暂时无法播放，请重新打开镜头重试"); });
$("copy-clip").addEventListener("click", () => copy(state.preview?.clip_url));
connectionInfo();
$("casting-project").value = localStorage.getItem("film-library-project") || "";
loadRoles(localStorage.getItem("film-library-role") || "").then(refresh);
setInterval(refresh, 4000);
