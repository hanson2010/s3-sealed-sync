"use strict";

const REFRESH = 2000;
const SHOWN_ROWS = 500;
const $ = (id) => document.getElementById(id);

const CHANGES = {
  Uploaded: "Uploaded",
  Downloaded: "Downloaded",
  Reused: "Renamed or copied",
  DeletedHere: "Deleted here",
  DeletedThere: "Deleted in the bucket",
  Folder: "Empty folder added or removed",
};

let trash = [];
const selected = new Set();
let lastActivity = "";
let needsSetup = null;
/// The checked setup that waits for the passphrase or a confirmation.
let checked = null;

/// Another program goes on in the background, with a page of its own.
let hasMoved = false;

class Closed extends Error {}

async function ask(request) {
  let response;
  try {
    response = await fetch("/ask", {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${sessionStorage.getItem("token")}`,
      },
      body: JSON.stringify(request),
    });
  } catch {
    throw new Closed("The program is not running. Start it, then open this page again.");
  }
  if (!response.ok) {
    throw new Closed("This page has expired. Open it again from the tray icon or with " +
      "`s3-sealed-sync open`.");
  }
  const answer = await response.json();
  if (answer.Error) throw new Error(answer.Error);
  return answer;
}

function close(error) {
  $("closed-text").textContent = error.message;
  $("closed").hidden = false;
  $("content").hidden = true;
}

function element(kind, text) {
  const made = document.createElement(kind);
  if (text !== undefined) made.textContent = text;
  return made;
}

const date = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" });
const time = (seconds) => date.format(new Date(seconds * 1000));

function size(bytes) {
  const units = ["bytes", "KB", "MB", "GB"];
  let unit = 0;
  while (bytes >= 1000 && unit < units.length - 1) {
    bytes /= 1000;
    unit += 1;
  }
  return `${unit && bytes < 10 ? bytes.toFixed(1) : Math.round(bytes)} ${units[unit]}`;
}

function describe(status) {
  if (status.needs_setup) return ["problem", "Not set up yet"];
  if (status.is_syncing) return ["busy", "Syncing"];
  if (status.is_paused) return ["paused", "Paused"];
  if (status.error) return ["problem", "Cannot sync at the moment"];
  if (status.question) return ["problem", "Waiting for you"];
  if (status.problems.length) return ["problem", "Some files are not synced"];
  if (!status.last_sync) return ["busy", "Starting"];
  return ["good", "Up to date"];
}

function fill(list, texts) {
  $(list).replaceChildren(...texts.map((text) => element("li", text)));
}

function show(status) {
  $("closed").hidden = true;
  $("content").hidden = false;
  $("folder").textContent = status.needs_setup ? "" : status.folder;
  if (status.needs_setup !== needsSetup) {
    const wasSetUpHere = needsSetup === true;
    needsSetup = status.needs_setup;
    $("running").hidden = needsSetup;
    $("welcome").hidden = !needsSetup;
    if (needsSetup) select("settings");
    else if (wasSetUpHere) select("activity");
  }

  const [look, text] = describe(status);
  $("dot").className = look;
  $("state-text").textContent = text;
  const last = status.last_sync
    ? `Last complete sync: ${time(status.last_sync)}`
    : "No complete sync since the start";
  $("state-detail").textContent = status.error || last;
  $("pause").textContent = status.is_paused ? "Resume" : "Pause";
  $("pause").dataset.request = status.is_paused ? "Resume" : "Pause";
  $("sync").disabled = status.is_syncing;

  $("question").hidden = !status.question;
  $("question-text").textContent = status.question || "";
  $("confirm").disabled = status.is_syncing;
  $("problems").hidden = !status.problems.length;
  fill("problem-list", status.problems);
  $("conflicts").hidden = !status.conflicts.length;
  fill("conflict-list", status.conflicts);
  showActivity(status.activity);
}

function showActivity(events) {
  // Only when it changed, to keep opened lists open.
  const now = JSON.stringify(events);
  if (now === lastActivity) return;
  lastActivity = now;
  $("event-list").replaceChildren(...events.toReversed().map((event) => {
    const item = element("li");
    const when = element("time", time(event.time));
    const what = element("div");
    what.append(element("span", event.text));
    if (event.changes.length) {
      const details = element("details");
      details.append(element("summary", "Files"));
      const list = element("ul");
      list.append(...event.changes.map(([change, path]) =>
        element("li", `${CHANGES[change] ?? change}: ${path}`)));
      details.append(list);
      what.append(details);
    }
    item.append(when, what);
    return item;
  }));
}

function matching() {
  const wanted = $("filter").value.trim().toLowerCase();
  return trash.filter((file) => file.path.toLowerCase().includes(wanted));
}

function showTrash() {
  const found = matching();
  const shown = found.slice(0, SHOWN_ROWS);
  $("trash-list").replaceChildren(...shown.map((file) => {
    const box = element("input");
    box.type = "checkbox";
    box.checked = selected.has(file.path);
    box.setAttribute("aria-label", `Select ${file.path}`);
    box.addEventListener("change", () => {
      if (box.checked) selected.add(file.path);
      else selected.delete(file.path);
      showSelection();
    });
    const row = element("tr");
    const cell = element("td");
    cell.append(box);
    const bytes = element("td", size(file.size));
    bytes.className = "number";
    row.append(cell, element("td", file.path), bytes, element("td", time(file.deleted)),
      element("td", file.device));
    return row;
  }));
  $("trash-table").hidden = !shown.length;
  if (!trash.length) $("trash-text").textContent = "The trash is empty.";
  else if (!found.length) $("trash-text").textContent = "No deleted file has this in its name.";
  else if (found.length > shown.length) {
    $("trash-text").textContent = `The last ${shown.length} of ${found.length} files. ` +
      "Filter by name to find others.";
  } else $("trash-text").textContent = "";
  showSelection();
}

function showSelection() {
  const shown = matching().slice(0, SHOWN_ROWS);
  const count = shown.filter((file) => selected.has(file.path)).length;
  $("all").checked = count > 0 && count === shown.length;
  $("all").indeterminate = count > 0 && count < shown.length;
  $("restore").disabled = !selected.size;
  $("restore").textContent = selected.size ? `Restore ${selected.size}` : "Restore";
}

async function loadTrash() {
  $("trash-text").textContent = "Loading. During a sync, this waits until it is finished.";
  const answer = await ask("Trash");
  trash = answer.Trash.filter((file) => !file.renamed_to);
  const paths = new Set(trash.map((file) => file.path));
  for (const path of selected) if (!paths.has(path)) selected.delete(path);
  showTrash();
}

async function restore() {
  const paths = [...selected];
  $("restore").disabled = true;
  $("trash-text").textContent = "Restoring.";
  const { Restored } = await ask({ Restore: { paths } });
  selected.clear();
  await loadTrash();
  const failed = Restored.report.failed.map(([path, reason]) => `${path}: ${reason}`);
  const count = Restored.paths.length;
  $("trash-text").textContent = [`${count} ${count === 1 ? "file" : "files"} restored.`,
    ...failed.map((text) => `Failed: ${text}`)].join(" ");
}

/// Runs something for a click, and shows what went wrong.
async function act(work) {
  try {
    await work();
  } catch (error) {
    if (error instanceof Closed) close(error);
    else if (!$("trash").hidden) $("trash-text").textContent = `Failed: ${error.message}`;
    else $("state-detail").textContent = `Failed: ${error.message}`;
  }
}

function select(tab) {
  for (const name of ["activity", "trash", "settings"]) {
    $(name).hidden = name !== tab;
    $(`${name}-tab`).setAttribute("aria-selected", String(name === tab));
  }
  if (tab === "trash") act(loadTrash);
  if (tab === "settings") {
    act(loadSettings);
    act(loadExclusions);
  }
}

async function loadSettings() {
  const { Settings } = await ask("Settings");
  const form = $("setup");
  for (const name of ["folder", "device", "endpoint", "bucket", "prefix"]) {
    form.elements[name].value = Settings[name];
  }
  form.elements.keys.value = Settings.keys_in_file ? "file" : "store";
  $("keys-help").hidden = needsSetup;
  for (const id of ["setup-id", "setup-secret"]) $(id).required = needsSetup;
  $("at-login").checked = Settings.starts_at_login;
  forgetSecrets();
  showStep(null);
}

function forgetSecrets() {
  for (const id of ["setup-id", "setup-secret", "setup-passphrase", "setup-again"]) $(id).value = "";
}

/// Shows the details, or what comes after they were checked.
function showStep(state) {
  const texts = {
    New: ["Choose a passphrase", "This is a new bucket. The passphrase encrypts it, and every " +
      "device needs it once. It cannot be recovered: without it, the files in the bucket are " +
      "lost. Write it down somewhere safe."],
    InUse: ["Enter the passphrase", "This bucket is already in use by another device of yours. " +
      "Enter the passphrase you chose there. Files that are already in the folder are combined " +
      "with those in the bucket."],
  };
  $("details").hidden = Boolean(state);
  $("second").hidden = !state;
  $("login").hidden = Boolean(state);
  $("exclusions").hidden = Boolean(state) || needsSetup;
  $("setup-back").hidden = !state;
  $("setup-next").textContent = state ? "Start syncing" : needsSetup ? "Continue" : "Save";
  $("setup-text").textContent = "";
  $("setup-passphrase").required = Boolean(state);
  $("setup-again").required = state === "New";
  $("again-fields").hidden = state !== "New";
  if (state) {
    [$("second-title").textContent, $("second-text").textContent] = texts[state];
    $("setup-passphrase").focus();
  } else {
    checked = null;
    for (const id of ["setup-passphrase", "setup-again"]) $(id).value = "";
  }
}

function enteredSetup() {
  const form = $("setup").elements;
  const setup = { keys_in_file: form.keys.value === "file" };
  for (const name of ["folder", "device", "endpoint", "bucket", "prefix", "access_key_id",
    "secret_access_key"]) {
    setup[name] = form[name].value;
  }
  return setup;
}

async function submitSetup() {
  if (!checked) {
    const setup = enteredSetup();
    const { Bucket } = await ask({ Inspect: setup });
    setup.expected = Bucket;
    if (Bucket !== "Same") {
      showStep(Bucket);
      checked = setup;
      return;
    }
    await ask({ SetUp: setup });
  } else {
    const passphrase = $("setup-passphrase").value;
    if (checked.expected === "New" && passphrase !== $("setup-again").value) {
      throw new Error("The two passphrases are different.");
    }
    await ask({ SetUp: { ...checked, passphrase } });
  }
  const isFirst = needsSetup;
  show((await ask("Status")).Status);
  if (!isFirst) {
    await loadSettings();
    $("setup-next").textContent = "Saved";
    setTimeout(() => showStep(null), 2000);
  }
}

async function sendSetup(event) {
  event.preventDefault();
  $("setup-text").textContent = "";
  $("setup-next").disabled = true;
  try {
    await submitSetup();
  } catch (error) {
    if (error instanceof Closed) close(error);
    else $("setup-text").textContent = `Failed: ${error.message}`;
  }
  $("setup-next").disabled = false;
}

async function setLogin() {
  $("login-text").textContent = "";
  const wanted = $("at-login").checked;
  try {
    if (await ask({ StartAtLogin: wanted }) === "Moves") {
      hasMoved = true;
      close(new Closed("The program now runs in the background and opens this page in a new tab. " +
        "You can close this one, and the terminal."));
    }
  } catch (error) {
    $("at-login").checked = !wanted;
    $("login-text").textContent = `Failed: ${error.message}`;
  }
}

const UNITS = { B: 1, KB: 2 ** 10, MB: 2 ** 20, GB: 2 ** 30 };
const APPLIES_TO = {
  FilesAndFolders: "Files and folders",
  Files: "Files",
  Folders: "Folders",
  Extension: "File extension",
};
const CRITERIA = {
  Equals: "is equal to",
  BeginsWith: "begins with",
  EndsWith: "ends with",
  Contains: "contains",
};
let defaultExclusions = null;

function choice(options, value, label) {
  const made = element("select");
  for (const [name, text] of Object.entries(options)) {
    made.append(new Option(text, name, false, name === value));
  }
  made.setAttribute("aria-label", label);
  return made;
}

function addRule(rule) {
  const row = element("tr");
  const enabled = element("input");
  enabled.type = "checkbox";
  enabled.checked = rule.enabled;
  enabled.setAttribute("aria-label", "Use this rule");
  const appliesTo = choice(APPLIES_TO, rule.applies_to, "Applies to");
  const criteria = choice(CRITERIA, rule.criteria, "Criteria");
  const target = element("input");
  target.type = "text";
  target.value = rule.target;
  target.required = true;
  target.spellcheck = false;
  target.setAttribute("aria-label", "Text");
  const remove = element("button", "Remove");
  remove.type = "button";
  remove.addEventListener("click", () => {
    row.remove();
    showRules();
  });
  const adapt = () => { criteria.hidden = appliesTo.value === "Extension"; };
  appliesTo.addEventListener("change", adapt);
  enabled.addEventListener("change", showRules);
  adapt();
  for (const part of [enabled, appliesTo, criteria, target, remove]) {
    const cell = element("td");
    cell.append(part);
    row.append(cell);
  }
  row.read = () => ({
    enabled: enabled.checked,
    applies_to: appliesTo.value,
    criteria: criteria.value,
    target: target.value,
  });
  $("rule-list").append(row);
  return target;
}

function showRules() {
  const rules = [...$("rule-list").rows].map((row) => row.read());
  $("rules").hidden = !rules.length;
  $("no-rules").hidden = Boolean(rules.length);
  $("rules-all").checked = rules.every((rule) => rule.enabled);
  $("rules-all").indeterminate = !$("rules-all").checked && rules.some((rule) => rule.enabled);
}

function showSizes() {
  const isOn = $("size-on").checked;
  $("size-range").hidden = !["Between", "Outside"].includes($("size-kind").value);
  for (const id of ["size-kind", "size-first", "size-first-unit", "size-second",
    "size-second-unit"]) {
    $(id).disabled = !isOn;
  }
}

function showSize(id, bytes) {
  const [unit] = Object.entries(UNITS).findLast(([, size]) => bytes >= size && bytes % size === 0)
    ?? ["B"];
  $(id).value = bytes / UNITS[unit];
  $(`${id}-unit`).value = unit;
}

const readSize = (id) => Math.round(Number($(id).value) * UNITS[$(`${id}-unit`).value]);

function showExclusions({ size, names }) {
  $("size-on").checked = size.enabled;
  $("size-kind").value = size.kind;
  showSize("size-first", size.first);
  showSize("size-second", size.second);
  showSizes();
  $("rule-list").replaceChildren();
  names.forEach(addRule);
  showRules();
  $("exclusions-text").textContent = "";
}

async function loadExclusions() {
  const { Exclusions } = await ask("Exclusions");
  defaultExclusions = Exclusions.defaults;
  showExclusions(Exclusions.current);
}

async function saveExclusions(event) {
  event.preventDefault();
  const button = $("exclusions-save");
  $("exclusions-text").textContent = "";
  button.disabled = true;
  try {
    await ask({ SetExclusions: {
      size: {
        enabled: $("size-on").checked,
        kind: $("size-kind").value,
        first: readSize("size-first"),
        second: readSize("size-second"),
      },
      names: [...$("rule-list").rows].map((row) => row.read()),
    } });
    await loadExclusions();
    button.textContent = "Saved";
    setTimeout(() => { button.textContent = "Save exclusions"; }, 2000);
  } catch (error) {
    if (error instanceof Closed) close(error);
    else $("exclusions-text").textContent = `Failed: ${error.message}`;
  }
  button.disabled = false;
}

async function refresh() {
  if (hasMoved) return;
  try {
    if (!document.hidden) show((await ask("Status")).Status);
  } catch (error) {
    if (!hasMoved) close(error);
  }
  setTimeout(refresh, REFRESH);
}

async function start() {
  const code = location.hash.slice(1);
  if (code) {
    history.replaceState(null, "", "/");
    try {
      const response = await fetch("/login", { method: "POST", body: code });
      if (response.ok) sessionStorage.setItem("token", await response.text());
    } catch {
      // `refresh` finds out and tells.
    }
  }
  $("sync").addEventListener("click", () => act(() => ask({ Sync: { confirm: false } })));
  $("confirm").addEventListener("click", () => act(() => ask({ Sync: { confirm: true } })));
  $("pause").addEventListener("click", () => act(async () => {
    await ask($("pause").dataset.request);
    show((await ask("Status")).Status);
  }));
  $("restore").addEventListener("click", () => act(restore));
  $("filter").addEventListener("input", showTrash);
  $("all").addEventListener("change", () => {
    for (const file of matching().slice(0, SHOWN_ROWS)) {
      if ($("all").checked) selected.add(file.path);
      else selected.delete(file.path);
    }
    showTrash();
  });
  $("activity-tab").addEventListener("click", () => select("activity"));
  $("trash-tab").addEventListener("click", () => select("trash"));
  $("settings-tab").addEventListener("click", () => select("settings"));
  $("setup").addEventListener("submit", sendSetup);
  $("setup-back").addEventListener("click", () => showStep(null));
  $("at-login").addEventListener("change", setLogin);
  for (const id of ["size-first-unit", "size-second-unit"]) {
    $(id).append(...Object.keys(UNITS).map((unit) => new Option(unit)));
  }
  $("size-on").addEventListener("change", showSizes);
  $("size-kind").addEventListener("change", showSizes);
  $("rules-all").addEventListener("change", () => {
    for (const row of $("rule-list").rows) row.cells[0].firstChild.checked = $("rules-all").checked;
    showRules();
  });
  $("rule-add").addEventListener("click", () => {
    const target = addRule(
      { enabled: true, applies_to: "FilesAndFolders", criteria: "Equals", target: "" });
    showRules();
    target.focus();
  });
  $("rules-default").addEventListener("click", () => {
    if (defaultExclusions) showExclusions(defaultExclusions);
  });
  $("exclusions").addEventListener("submit", saveExclusions);
  refresh();
}

// A second `open` may reuse this tab and only change the part after `#`.
addEventListener("hashchange", () => location.reload());
start();
