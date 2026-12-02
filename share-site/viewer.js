const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true });

const PAGE_FORMAT = "sona-meeting-page-v1";
const PAGE_KEYS = [
  "format",
  "title",
  "for_person",
  "date",
  "duration_s",
  "summary",
  "decisions",
  "action_items",
  "notes",
  "speakers",
  "transcript",
  "audio",
  "shared_at",
  "expires_at",
];
const MAX_TITLE_CHARS = 240;
const MAX_TEXT_BYTES = 64 * 1024;
const MAX_TURNS = 20_000;
const MAX_PAGE_BYTES = 8 * 1024 * 1024;
const MAX_AUDIO_PARTS = 64;
const MAX_AUDIO_PART_BYTES = 24 * 1024 * 1024;
const ENCRYPTED_PAYLOAD_OVERHEAD = 12 + 16;
const AUDIO_FETCHES = 3;
const FIRST_TURNS = 200;
const TURN_BATCH = 1000;
const LONG_TRANSCRIPT = 400;
const rfc3339 =
  /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,9})?(?:Z|[+-]\d{2}:\d{2})$/u;
const slugPattern = /^[A-Za-z0-9_-]{22}$/u;
const audioType = /^audio\/[a-z0-9][a-z0-9.+-]{0,63}$/u;
const localFileName = /^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/u;
const fetchOptions = {
  cache: "no-store",
  credentials: "omit",
  referrerPolicy: "no-referrer",
};
const momentPattern = /^(0|[1-9][0-9]{0,5})$/u;


const STATES = {
  missingKey: [
    "This link is missing its key",
    "Ask the person who shared it for the whole link, including the part after the #.",
  ],
  gone: [
    "This page was removed or has expired",
    "Ask the person who shared it for a new link.",
  ],
  wrongKey: [
    "This key does not open these notes",
    "The link may have been cut short. Copy the whole link and open it again.",
  ],
  unreadable: [
    "These notes could not be read",
    "Ask the person who shared them for a new link.",
  ],
  offline: [
    "The notes could not be loaded",
    "Check your connection and reload the page.",
  ],
};

const dayFormat = new Intl.DateTimeFormat("en-US", { dateStyle: "long" });
const momentFormat = new Intl.DateTimeFormat("en-US", {
  dateStyle: "long",
  timeStyle: "short",
});

function utf8(value) {
  return encoder.encode(value);
}

function base64UrlDecode(value) {
  if (!/^[A-Za-z0-9_-]*$/u.test(value) || value.length % 4 === 1) return null;
  try {
    const padded =
      value.replaceAll("-", "+").replaceAll("_", "/") +
      "=".repeat((4 - (value.length % 4)) % 4);
    const binary = atob(padded);
    const bytes = new Uint8Array(binary.length);
    for (let index = 0; index < binary.length; index += 1)
      bytes[index] = binary.charCodeAt(index);
    return bytes;
  } catch {
    return null;
  }
}

function base64UrlEncode(value) {
  let binary = "";
  for (let offset = 0; offset < value.length; offset += 0x8000) {
    binary += String.fromCharCode(
      ...value.subarray(offset, Math.min(offset + 0x8000, value.length)),
    );
  }
  return btoa(binary)
    .replaceAll("+", "-")
    .replaceAll("/", "_")
    .replace(/=+$/u, "");
}

function u32(value) {
  const bytes = new Uint8Array(4);
  new DataView(bytes.buffer).setUint32(0, value, false);
  return bytes;
}

function concat(parts) {
  const length = parts.reduce((total, part) => total + part.length, 0);
  const output = new Uint8Array(length);
  let offset = 0;
  for (const part of parts) {
    output.set(part, offset);
    offset += part.length;
  }
  return output;
}

function record(...values) {
  const fields = values.map((value) => {
    if (value instanceof Uint8Array) return value;
    return utf8(String(value));
  });
  const parts = [];
  for (const field of fields) parts.push(u32(field.length), field);
  return concat(parts);
}

function requireValue(condition) {
  if (!condition) throw new Error("invalid shared page");
}

function isJsonObject(value) {
  return (
    !Array.isArray(value) &&
    !(value instanceof Function) &&
    Object(value) === value
  );
}

function isJsonString(value) {
  return (
    Object.prototype.toString.call(value) === "[object String]" &&
    !(value instanceof String)
  );
}

async function shareKey(root, shareId, index, total, domain) {
  const inputKey = await crypto.subtle.importKey("raw", root, "HKDF", false, [
    "deriveKey",
  ]);
  return crypto.subtle.deriveKey(
    {
      name: "HKDF",
      hash: "SHA-256",
      salt: utf8("sona-share-v1"),
      info: record("sona-share-key-v1", shareId, index, total, domain),
    },
    inputKey,
    { name: "AES-GCM", length: 256 },
    false,
    ["decrypt"],
  );
}

async function decryptPayload(root, shareId, index, total, domain, payload) {
  requireValue(root.length === 32 && payload.length >= 28);
  const key = await shareKey(root, shareId, index, total, domain);
  const decrypted = await crypto.subtle.decrypt(
    {
      name: "AES-GCM",
      iv: payload.subarray(0, 12),
      additionalData: record(
        "sona-share-aad-v1",
        shareId,
        index,
        total,
        domain,
      ),
      tagLength: 128,
    },
    key,
    payload.subarray(12),
  );
  return new Uint8Array(decrypted);
}

function parseFragment(hash) {
  const params = new URLSearchParams(
    hash.startsWith("#") ? hash.slice(1) : hash,
  );
  const seen = new Set();
  params.forEach((_value, key) => seen.add(key));
  requireValue(
    seen.size >= 2 &&
      seen.size <= 3 &&
      seen.has("v") &&
      seen.has("k") &&
      [...seen].every((key) => key === "v" || key === "k" || key === "t") &&
      params.getAll("v").length === 1 &&
      params.getAll("k").length === 1 &&
      params.getAll("t").length <= 1,
  );
  requireValue(params.get("v") === "1");
  const encoded = params.get("k");
  const root = base64UrlDecode(encoded);
  requireValue(
    root !== null && root.length === 32 && base64UrlEncode(root) === encoded,
  );
  const stamp = params.get("t");
  requireValue(stamp === null || momentPattern.test(stamp));
  return { root, key: encoded, moment: stamp === null ? null : Number(stamp) };
}

function exactKeys(value, keys) {
  if (!isJsonObject(value)) return false;
  const own = Object.keys(value);
  return (
    own.length === keys.length &&
    keys.every((key) => Object.prototype.hasOwnProperty.call(value, key))
  );
}

function isText(value) {
  return (
    isJsonString(value) &&
    value.length > 0 &&
    (value.length * 3 <= MAX_TEXT_BYTES ||
      utf8(value).length <= MAX_TEXT_BYTES)
  );
}

function isMoment(value) {
  return (
    isJsonString(value) &&
    rfc3339.test(value) &&
    Number.isFinite(Date.parse(value))
  );
}

function isSeconds(value) {
  return Number.isFinite(value) && value >= 0;
}

function isTextList(value) {
  return Array.isArray(value) && value.length > 0 && value.every(isText);
}

function isActionItem(value) {
  return (
    exactKeys(value, ["text", "owner", "due"]) &&
    isText(value.text) &&
    (value.owner === null || isText(value.owner)) &&
    (value.due === null || isText(value.due))
  );
}

function isAudio(value) {
  const keys = ["type", "parts", "bytes", "duration_s"];
  if (
    !isJsonObject(value) ||
    !isJsonString(value.type) ||
    !audioType.test(value.type) ||
    !Number.isSafeInteger(value.parts) ||
    value.parts < 1 ||
    !Number.isSafeInteger(value.bytes) ||
    value.bytes <= 0 ||
    !isSeconds(value.duration_s)
  ) return false;
  if (exactKeys(value, keys)) {
    return value.parts <= MAX_AUDIO_PARTS &&
      value.bytes <= value.parts * MAX_AUDIO_PART_BYTES;
  }
  if (!exactKeys(value, [...keys, "segments"]) || value.type !== "audio/mp4") return false;
  const timeline = value.segments;
  if (
    !exactKeys(timeline, ["sample_rate", "parts"]) ||
    !Number.isSafeInteger(timeline.sample_rate) ||
    timeline.sample_rate <= 0 ||
    !Array.isArray(timeline.parts) ||
    timeline.parts.length !== value.parts
  ) return false;
  let end = 0;
  let bytes = 0;
  for (const part of timeline.parts) {
    if (
      !exactKeys(part, ["start_frame", "frames", "bytes"]) ||
      part.start_frame !== end ||
      !Number.isSafeInteger(part.frames) ||
      part.frames <= 0 ||
      !Number.isSafeInteger(part.bytes) ||
      part.bytes <= 0 ||
      part.bytes > MAX_AUDIO_PART_BYTES
    ) return false;
    end += part.frames;
    bytes += part.bytes;
    if (!Number.isSafeInteger(end) || bytes > value.bytes) return false;
  }
  return bytes === value.bytes && Math.ceil(end / timeline.sample_rate) === value.duration_s;
}

function isTurn(value, speakerCount) {
  return (
    exactKeys(value, ["s", "t", "text"]) &&
    Number.isInteger(value.s) &&
    value.s >= 0 &&
    value.s < speakerCount &&
    isSeconds(value.t) &&
    isText(value.text)
  );
}

function parsePage(page) {
  requireValue(exactKeys(page, PAGE_KEYS) && page.format === PAGE_FORMAT);
  if (page.title === null) {
    requireValue(page.date === null && page.duration_s === null);
  } else {
    requireValue(
      isText(page.title) &&
        [...page.title].length <= MAX_TITLE_CHARS &&
        (page.date === null || isMoment(page.date)) &&
        (page.duration_s === null || isSeconds(page.duration_s)),
    );
  }
  requireValue(
    page.for_person === null ||
      (isText(page.for_person) &&
        [...page.for_person].length <= MAX_TITLE_CHARS),
  );
  for (const key of ["summary", "decisions", "notes"])
    requireValue(page[key] === null || isTextList(page[key]));
  requireValue(
    page.action_items === null ||
      (Array.isArray(page.action_items) &&
        page.action_items.length > 0 &&
        page.action_items.every(isActionItem)),
  );
  if (page.transcript === null) {
    requireValue(page.speakers === null);
  } else {
    requireValue(
      isTextList(page.speakers) &&
        Array.isArray(page.transcript) &&
        page.transcript.length > 0 &&
        page.transcript.length <= MAX_TURNS &&
        page.transcript.every((turn) => isTurn(turn, page.speakers.length)),
    );
  }
  requireValue(page.audio === null || isAudio(page.audio));
  requireValue(
    isMoment(page.shared_at) &&
      (page.expires_at === null || isMoment(page.expires_at)),
  );
  return page;
}

function node(tag, className, text) {
  const element = document.createElement(tag);
  if (className) element.className = className;
  if (text !== undefined) element.append(document.createTextNode(text));
  return element;
}

function twoDigits(value) {
  return String(value).padStart(2, "0");
}

function clock(seconds) {
  const whole = Math.floor(seconds);
  const hours = Math.floor(whole / 3600);
  const minutes = Math.floor((whole % 3600) / 60);
  const rest = twoDigits(whole % 60);
  return hours > 0
    ? `${hours}:${twoDigits(minutes)}:${rest}`
    : `${minutes}:${rest}`;
}

function clockWidth(seconds) {
  if (seconds >= 36_000) return "hh";
  if (seconds >= 3600) return "h";
  if (seconds >= 600) return "mm";
  return "m";
}

function duration(seconds) {
  if (seconds < 60) return `${Math.max(1, Math.round(seconds))} sec`;
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) return `${minutes} min`;
  const hours = Math.floor(minutes / 60);
  const rest = minutes % 60;
  return rest === 0 ? `${hours} hr` : `${hours} hr ${rest} min`;
}

const view = document.getElementById("view");
const recording = {
  slot: node("div", "recording"),
  audio: null,
  ready: false,
  started: false,
  load: null,
  abort: null,
  url: null,
  offset: 0,
  seek: null,
  duration: null,
  suspend: null,
};
let generation = 0;
let transcript = null;
let published = false;
let currentPage = null;
let pendingMoment = null;
let playFromButton = null;
let momentMarked = null;


function showState([title, detail]) {
  generation += 1;
  transcript = null;
  currentPage = null;
  discardAudio();
  document.title = title;
  view.replaceChildren(node("h1", null, title), node("p", null, detail));
}

function section(title, ...content) {
  const element = node("section");
  element.append(node("h2", null, title), ...content);
  return element;
}

function paragraphs(texts) {
  return texts.map((text) => node("p", null, text));
}

function list(items, render) {
  const element = node("ul");
  for (const item of items) element.append(render(item));
  return element;
}

function actionItem(item) {
  const element = node("li", null, item.text);
  const meta = [];
  if (item.owner !== null) meta.push(item.owner);
  if (item.due !== null)
    meta.push(meta.length === 0 ? `Due ${item.due}` : `due ${item.due}`);
  if (meta.length > 0) element.append(node("span", "owner", meta.join(", ")));
  return element;
}

function turnAt(view, seconds) {
  let low = 0;
  let high = view.times.length;
  while (low < high) {
    const middle = (low + high) >>> 1;
    if (view.times[middle] <= seconds) low = middle + 1;
    else high = middle;
  }
  return low === 0 ? -1 : view.order[low - 1];
}

function markPlaying() {
  if (transcript === null || !transcript.timed || !recording.started || recording.audio === null) return;
  const index = turnAt(transcript, recording.offset + recording.audio.currentTime);
  if (index === transcript.active) return;
  const previous = transcript.items[transcript.active];
  if (previous !== undefined) previous.removeAttribute("aria-current");
  transcript.active = index;
  const current = transcript.items[index];
  if (current !== undefined) current.setAttribute("aria-current", "true");
}

function setTimesEnabled(enabled) {
  if (transcript === null || !transcript.timed) return;
  for (const item of transcript.items) {
    item.firstChild.disabled = !enabled || outsideRecording(currentPage.transcript[item.firstChild.dataset.index].t);
  }
}

function outsideRecording(seconds) {
  return recording.duration !== null && (seconds < 0 || seconds >= recording.duration);
}

function copyMoment(index, button) {
  if (currentPage === null || currentPage.transcript === null) return;
  const url = new URL(location.href);
  const params = new URLSearchParams(
    url.hash.startsWith("#") ? url.hash.slice(1) : url.hash,
  );
  params.delete("t");
  params.append("t", String(Math.floor(currentPage.transcript[index].t)));
  url.hash = params.toString();
  navigator.clipboard.writeText(url.toString()).then(
    () => {
      button.textContent = "Copied";
      setTimeout(() => {
        button.textContent = "Copy link";
      }, 1500);
    },
    () => {},
  );
}

function discardAudio() {
  recording.abort?.abort();
  recording.abort = null;
  recording.load = null;
  recording.seek = null;
  recording.duration = null;
  recording.suspend = null;
  recording.offset = 0;
  if (recording.audio !== null) recording.audio.pause();
  recording.audio = null;
  if (recording.url !== null) URL.revokeObjectURL(recording.url);
  recording.url = null;
  recording.ready = false;
}

function playAt(seconds) {
  if (recording.seek !== null) {
    recording.seek(seconds, true);
    return;
  }
  if (recording.audio === null) {
    pendingMoment = seconds;
    recording.load?.();
    return;
  }
  recording.audio.currentTime = seconds;
  recording.audio.play().catch(() => {});
}

function showPlayFrom(seconds) {
  if (playFromButton === null) {
    playFromButton = node("button", "playfrom");
    playFromButton.type = "button";
    playFromButton.addEventListener("click", () => {
      if (pendingMoment !== null) playAt(pendingMoment);
    });
  }
  if (!playFromButton.isConnected) recording.slot.append(playFromButton);
  playFromButton.textContent = `Play from ${clock(seconds)}`;
}

function clearMoment() {
  if (momentMarked !== null) {
    momentMarked.removeAttribute("data-moment");
    momentMarked = null;
  }
  if (playFromButton !== null) {
    playFromButton.remove();
    playFromButton = null;
  }
  pendingMoment = null;
}

async function applyMoment(seconds) {
  if (
    currentPage === null ||
    currentPage.transcript === null ||
    transcript === null
  )
    return;
  const renderGeneration = generation;
  let low = 0;
  let high = transcript.times.length;
  while (low < high) {
    const middle = (low + high) >>> 1;
    if (Math.floor(transcript.times[middle]) <= seconds) low = middle + 1;
    else high = middle;
  }
  const target = transcript.order[Math.max(0, low - 1)];
  while (
    transcript.items.length <= target &&
    transcript.items.length < currentPage.transcript.length
  ) {
    const start = transcript.items.length;
    appendTurns(
      currentPage,
      start,
      Math.min(start + TURN_BATCH, currentPage.transcript.length),
    );
    await nextPaint();
    if (renderGeneration !== generation) return;
  }
  const item = transcript.items[target];
  if (item === undefined) return;
  clearMoment();
  item.setAttribute("data-moment", "");
  momentMarked = item;
  item.scrollIntoView({ block: "center" });
  pendingMoment = seconds;
  if (
    recording.seek === null && recording.audio !== null &&
    Number.isFinite(recording.audio.duration)
  ) {
    recording.audio.currentTime = seconds;
    showPlayFrom(seconds);
  } else if (recording.load !== null || (recording.seek !== null && !outsideRecording(seconds))) {
    showPlayFrom(seconds);
  }
}

function turnItem(page, index, timed) {
  const turn = page.transcript[index];
  const time = clock(turn.t);
  const item = node("li", "turn");
  let stamp;
  if (timed) {
    stamp = node("button", "time", time);
    stamp.type = "button";
    stamp.dataset.index = String(index);
    stamp.disabled = !recording.ready || outsideRecording(turn.t);
    stamp.setAttribute("aria-label", `Play from ${time}`);
  } else {
    stamp = node("span", "time", time);
  }
  const said = node("div", "said");
  said.append(
    node("span", "who", page.speakers[turn.s]),
    node("p", null, turn.text),
  );
  item.append(stamp, said);
  if (published && currentPage !== null && currentPage.transcript !== null) {
    const link = node("button", "moment", "Copy link");
    link.type = "button";
    link.dataset.index = String(index);
    link.setAttribute("aria-label", "Copy link to this moment");
    item.append(link);
  }
  if (transcript !== null && index === transcript.active)
    item.setAttribute("aria-current", "true");
  return item;
}

function appendTurns(page, start, end) {
  const fragment = document.createDocumentFragment();
  for (let index = start; index < end; index += 1) {
    const item = turnItem(page, index, transcript.timed);
    transcript.items.push(item);
    fragment.append(item);
  }
  transcript.list.append(fragment);
}

async function fillTranscript(page, renderGeneration) {
  const total = page.transcript.length;
  while (transcript.items.length < total) {
    await new Promise((resolve) => setTimeout(resolve, 0));
    if (renderGeneration !== generation) return;
    appendTurns(
      page,
      transcript.items.length,
      Math.min(total, transcript.items.length + TURN_BATCH),
    );
  }
}

function transcriptSection(page) {
  const turns = page.transcript;
  const order = turns.map((_turn, index) => index);
  order.sort((a, b) => turns[a].t - turns[b].t || a - b);
  const times = Float64Array.from(order, (index) => turns[index].t);
  const listElement = node("ol", "transcript");
  listElement.dataset.clock = clockWidth(times[times.length - 1]);
  if (turns.length > LONG_TRANSCRIPT) listElement.dataset.long = "";
  transcript = {
    list: listElement,
    items: [],
    order,
    times,
    active: -1,
    timed: page.audio !== null,
  };
  listElement.addEventListener("click", (event) => {
    const target = event.target;
    if (!(target instanceof Element)) return;
    const button = target.closest("button[data-index]");
    if (button === null || button.disabled) return;
    const index = Number(button.dataset.index);
    if (button.classList.contains("moment")) copyMoment(index, button);
    else playAt(turns[index].t);
  });
  appendTurns(page, 0, Math.min(turns.length, FIRST_TURNS));
  return section("Transcript", listElement);
}

function footer(page) {
  const element = node("footer");
  let when = `Shared ${dayFormat.format(new Date(page.shared_at))}.`;
  if (page.expires_at !== null)
    when += ` This link stops working ${momentFormat.format(new Date(page.expires_at))}.`;
  const what =
    page.audio === null
      ? "The text is decrypted in this browser with the key at the end of the link."
      : "The text and recording are decrypted in this browser with the key at the end of the link.";
  element.append(node("p", null, when), node("p", null, what));
  if (published) {
    const print = node("button", "print", "Print or save as PDF");
    print.type = "button";
    print.addEventListener("click", () => window.print());
    const line = node("p");
    line.append(print);
    element.append(line);
  }
  return element;
}

function renderPage(page) {
  generation += 1;
  transcript = null;
  clearMoment();
  currentPage = page;
  const title = page.title ?? "Meeting notes";
  const content = [node("h1", null, title)];
  const when = [];
  if (page.date !== null) when.push(momentFormat.format(new Date(page.date)));
  if (page.duration_s !== null) when.push(duration(page.duration_s));
  if (when.length > 0) {
    const line = node("p", "date");
    line.append(
      ...when.flatMap((text, index) => [
        ...(index > 0 ? [" · "] : []),
        node("span", "together", text),
      ]),
    );
    content.push(line);
  }
  if (page.for_person !== null)
    content.push(node("p", "for", `For ${page.for_person}`));
  if (page.audio !== null) content.push(recording.slot);
  if (page.summary !== null)
    content.push(section("Summary", ...paragraphs(page.summary)));
  if (page.decisions !== null)
    content.push(
      section(
        "Decisions",
        list(page.decisions, (text) => node("li", null, text)),
      ),
    );
  if (page.action_items !== null)
    content.push(section("Action items", list(page.action_items, actionItem)));
  if (page.notes !== null)
    content.push(section("Notes", ...paragraphs(page.notes)));
  if (page.transcript !== null) content.push(transcriptSection(page));
  content.push(footer(page));
  view.replaceChildren(...content);
  if (page.transcript !== null) void fillTranscript(page, generation);
  markPlaying();
}

function useAudio(audio) {
  recording.audio = audio;
  audio.controls = true;
  audio.preload = "metadata";
  audio.setAttribute("aria-label", "Recording");
  audio.addEventListener("timeupdate", markPlaying);
  audio.addEventListener("seeked", markPlaying);
  audio.addEventListener(
    "play",
    () => {
      recording.started = true;
      recording.slot.classList.add("following");
      markPlaying();
    },
    { once: true },
  );
  audio.addEventListener("error", () => recordingFailed());
  recording.ready = true;
  recording.slot.replaceChildren(audio);
  setTimesEnabled(true);
  audio.addEventListener("loadedmetadata", () => {
    if (pendingMoment === null || recording.audio !== audio) return;
    audio.currentTime = pendingMoment;
    showPlayFrom(pendingMoment);
  });
}

function recordingNote(text) {
  recording.ready = false;
  recording.slot.classList.remove("following");
  recording.slot.replaceChildren(node("p", "quiet", text));
  setTimesEnabled(false);
}

function recordingFailed() {
  recordingNote("The recording could not be loaded. The notes are complete.");
}

function nextPaint() {
  return new Promise((resolve) =>
    requestAnimationFrame(() => setTimeout(resolve, 0)),
  );
}

async function loadAudio(root, slug, directory, audio, signal) {
  const parts = Array.from({ length: audio.parts });
  let next = 0;
  const worker = async () => {
    while (next < audio.parts) {
      const index = next;
      next += 1;
      const response = await fetch(
        new URL(`audio.${index}.sona`, directory),
        { ...fetchOptions, signal },
      );
      requireValue(response.ok);
      const payload = new Uint8Array(await response.arrayBuffer());
      requireValue(
        payload.length > ENCRYPTED_PAYLOAD_OVERHEAD &&
          payload.length <= MAX_AUDIO_PART_BYTES + ENCRYPTED_PAYLOAD_OVERHEAD,
      );
      parts[index] = await decryptPayload(
        root,
        slug,
        index,
        audio.parts,
        "chunk",
        payload,
      );
    }
  };
  await Promise.all(
    Array.from({ length: Math.min(AUDIO_FETCHES, audio.parts) }, worker),
  );
  requireValue(
    parts.reduce((total, part) => total + part.length, 0) === audio.bytes,
  );
  return new Blob(parts, { type: audio.type });
}

async function loadSegment(place, root, index, total, bytes, signal) {
  const response = await fetch(new URL(`audio.${index}.sona`, place.directory), { ...fetchOptions, signal });
  requireValue(response.ok && response.body !== null);
  const expected = bytes + ENCRYPTED_PAYLOAD_OVERHEAD;
  const payload = new Uint8Array(expected);
  const reader = response.body.getReader();
  let received = 0;
  let complete = false;
  try {
    for (;;) {
      const chunk = await reader.read();
      if (chunk.done) break;
      requireValue(chunk.value.length <= expected - received);
      payload.set(chunk.value, received);
      received += chunk.value.length;
    }
    requireValue(received === expected);
    complete = true;
  } finally {
    if (!complete) void reader.cancel().catch(() => {});
    reader.releaseLock();
  }
  const plaintext = await decryptPayload(root, place.slug, index, total, "chunk", payload);
  requireValue(plaintext.length === bytes);
  const blob = new Blob([plaintext], { type: "audio/mp4" });
  plaintext.fill(0);
  return blob;
}

function offerSegmentedRecording(place, key, page) {
  const timeline = page.audio.segments;
  const rate = timeline.sample_rate;
  const last = timeline.parts.at(-1);
  const frames = last.start_frame + last.frames;
  const seek = node("input", "recording-position");
  seek.type = "range";
  seek.min = "0";
  seek.max = String((frames - 1) / rate);
  seek.step = "any";
  seek.value = "0";
  seek.setAttribute("aria-label", "Recording position");
  const time = node("span", "quiet");
  const button = node("button", "playfrom", "Play recording");
  button.type = "button";
  const audio = node("audio");
  audio.controls = true;
  audio.preload = "metadata";
  audio.hidden = true;
  audio.setAttribute("aria-label", "Recording");
  const status = node("p", "quiet");
  status.setAttribute("role", "status");
  let requested = null;
  let active = -1;
  let ready = false;
  let clipEvents = null;
  const updatePosition = (seconds) => {
    seek.value = String(seconds);
    seek.setAttribute("aria-valuetext", clock(seconds));
    time.textContent = `${clock(seconds)} / ${clock(frames / rate)}`;
  };
  const reset = () => {
    clipEvents?.abort();
    ready = false;
    audio.pause();
    audio.hidden = true;
    if (audio.hasAttribute("src")) {
      audio.removeAttribute("src");
      audio.load();
    }
    if (recording.url !== null) URL.revokeObjectURL(recording.url);
    recording.url = null;
  };
  const offerRetry = () => {
    reset();
    active = -1;
    status.textContent = "";
    button.hidden = false;
    button.textContent = "Retry loading recording";
  };
  const select = async (seconds, shouldPlay) => {
    if (currentPage !== page || !isSeconds(seconds) || outsideRecording(seconds)) return;
    let low = 0;
    let high = timeline.parts.length;
    while (low + 1 < high) {
      const mid = (low + high) >>> 1;
      if (timeline.parts[mid].start_frame / rate <= seconds) low = mid;
      else high = mid;
    }
    const index = low;
    const part = timeline.parts[index];
    const offset = part.start_frame / rate;
    requested = seconds;
    updatePosition(seconds);
    if (active === index && ready) {
      audio.currentTime = seconds - offset;
      if (shouldPlay) void audio.play().catch(() => {});
      return;
    }
    recording.abort?.abort();
    reset();
    active = index;
    const abort = new AbortController();
    recording.abort = abort;
    const stillCurrent = () => currentPage === page && recording.abort === abort;
    button.hidden = true;
    status.textContent = "Loading recording…";
    let link;
    try {
      link = parseFragment(location.hash);
      requireValue(link.key === key);
      const blob = await loadSegment(place, link.root, index, timeline.parts.length, part.bytes, abort.signal);
      if (!stillCurrent() || abort.signal.aborted) return;
      clipEvents = abort;
      const eventOptions = { once: true, signal: abort.signal };
      audio.addEventListener("loadedmetadata", () => {
        if (!stillCurrent()) return;
        // AAC presentation duration may be reported at the MP4 movie timescale.
        if (!Number.isFinite(audio.duration) || Math.abs(audio.duration - part.frames / rate) > 0.001) {
          recording.abort = null;
          offerRetry();
          return;
        }
        recording.abort = null;
        recording.offset = offset;
        ready = true;
        audio.currentTime = seconds - offset;
        audio.hidden = false;
        status.textContent = "";
        if (shouldPlay) void audio.play().catch(() => {});
      }, eventOptions);
      audio.addEventListener("error", () => {
        if (currentPage !== page || clipEvents !== abort) return;
        recording.abort = null;
        offerRetry();
      }, eventOptions);
      recording.url = URL.createObjectURL(blob);
      audio.src = recording.url;
    } catch {
      if (stillCurrent()) {
        recording.abort = null;
        offerRetry();
      }
    } finally {
      link?.root.fill(0);
      if (stillCurrent() && abort.signal.aborted) {
        recording.abort = null;
        offerRetry();
      }
    }
  };
  recording.seek = (seconds, shouldPlay) => { void select(seconds, shouldPlay); };
  recording.suspend = () => {
    if (recording.abort !== null) {
      recording.abort.abort();
      recording.abort = null;
      offerRetry();
    }
    audio.pause();
  };
  recording.duration = frames / rate;
  recording.audio = audio;
  recording.ready = true;
  button.addEventListener("click", () => {
    const initial = pendingMoment !== null && !outsideRecording(pendingMoment) ? pendingMoment : 0;
    recording.seek?.(requested ?? initial, true);
  });
  seek.addEventListener("input", () => {
    seek.setAttribute("aria-valuetext", clock(seek.valueAsNumber));
  });
  seek.addEventListener("change", () => recording.seek?.(seek.valueAsNumber, !audio.paused));
  const update = () => {
    if (!ready) return;
    updatePosition(recording.offset + audio.currentTime);
    markPlaying();
  };
  audio.addEventListener("timeupdate", update);
  audio.addEventListener("seeked", update);
  audio.addEventListener("play", () => {
    recording.started = true;
    recording.slot.classList.add("following");
    update();
  });
  audio.addEventListener("ended", () => {
    if (!ready || active + 1 >= timeline.parts.length) return;
    const part = timeline.parts[active + 1];
    recording.seek?.(part.start_frame / rate, true);
  });
  updatePosition(0);
  recording.slot.replaceChildren(button, audio, seek, time, status);
}

function pageLocation(pathname) {
  const segments = pathname.split("/");
  const last = segments.at(-1);
  if (last === "" || last === "index.html") segments.pop();
  const slug = segments.at(-1);
  if (slug === undefined || !slugPattern.test(slug)) return null;
  return { slug, directory: new URL(`${segments.join("/")}/`, location.origin) };
}

function offerRecording(place, key, page) {
  const offer = (label) => {
    recording.ready = true;
    const button = node("button", "playfrom", label);
    button.type = "button";
    button.addEventListener("click", () => playAt(pendingMoment ?? 0));
    recording.slot.replaceChildren(button);
    setTimesEnabled(true);
  };
  recording.load = async () => {
    if (recording.abort !== null || currentPage !== page) return;
    const abort = new AbortController();
    recording.abort = abort;
    let link;
    try {
      link = parseFragment(location.hash);
      requireValue(link.key === key);
      recording.slot.replaceChildren(node("p", "quiet", "Loading recording…"));
      const blob = await loadAudio(link.root, place.slug, place.directory, page.audio, abort.signal);
      if (abort.signal.aborted || currentPage !== page) return;
      const audio = document.createElement("audio");
      recording.url = URL.createObjectURL(blob);
      audio.src = recording.url;
      useAudio(audio);
      audio.addEventListener("loadedmetadata", () => {
        if (recording.audio === audio) playAt(pendingMoment ?? 0);
      }, { once: true });
    } catch {
      if (!abort.signal.aborted && currentPage === page) offer("Retry loading recording");
      abort.abort();
    } finally {
      link?.root.fill(0);
      if (recording.abort === abort) recording.abort = null;
    }
  };
  offer("Play recording");
}

async function openPublished() {
  let link;
  try {
    link = parseFragment(location.hash);
  } catch {
    showState(STATES.missingKey);
    return;
  }
  const { root, key, moment: initialMoment } = link;
  try {
    const place = pageLocation(location.pathname);
    if (place === null) {
      showState(STATES.gone);
      return;
    }
    let payload;
    try {
      const response = await fetch(
        new URL("page.sona", place.directory),
        fetchOptions,
      );
      if (response.status === 404) {
        showState(STATES.gone);
        return;
      }
      if (!response.ok) {
        showState(STATES.offline);
        return;
      }
      payload = new Uint8Array(await response.arrayBuffer());
    } catch {
      showState(STATES.offline);
      return;
    }
    if (
      payload.length <= ENCRYPTED_PAYLOAD_OVERHEAD ||
      payload.length > MAX_PAGE_BYTES + ENCRYPTED_PAYLOAD_OVERHEAD
    ) {
      showState(STATES.unreadable);
      return;
    }
    let plaintext;
    try {
      plaintext = await decryptPayload(
        root,
        place.slug,
        0,
        1,
        "manifest",
        payload,
      );
    } catch {
      showState(STATES.wrongKey);
      return;
    }
    let page;
    try {
      page = parsePage(JSON.parse(decoder.decode(plaintext)));
    } catch {
      showState(STATES.unreadable);
      return;
    } finally {
      plaintext.fill(0);
    }
    if (page.audio?.segments !== undefined) offerSegmentedRecording(place, key, page);
    else if (page.audio !== null) offerRecording(place, key, page);
    published = true;
    renderPage(page);
    if (initialMoment !== null) void applyMoment(initialMoment);
    window.addEventListener("hashchange", () => {
      let next;
      try {
        next = parseFragment(location.hash);
      } catch {
        showState(STATES.missingKey);
        return;
      }
      next.root.fill(0);
      if (recording.seek !== null) recording.suspend?.();
      if (next.key !== key || currentPage === null) {
        location.reload();
        return;
      }
      if (next.moment === null) clearMoment();
      else void applyMoment(next.moment);
    });
    window.addEventListener("pagehide", (event) => {
      if (event.persisted) {
        if (recording.suspend !== null) recording.suspend();
        else recording.abort?.abort();
      } else {
        discardAudio();
      }
    });
  } finally {
    root.fill(0);
  }
}

function previewAudioName() {
  const element = document.getElementById("sona-audio");
  if (element === null) return null;
  try {
    const name = JSON.parse(element.textContent);
    return isJsonString(name) && localFileName.test(name) ? name : null;
  } catch {
    return null;
  }
}

function renderPreview(source, audioName) {
  let page;
  try {
    const json = JSON.stringify(source);
    requireValue(utf8(json).length <= MAX_PAGE_BYTES);
    page = parsePage(JSON.parse(json));
  } catch {
    showState(STATES.unreadable);
    return false;
  }
  if (page.audio === null) {
    if (recording.audio !== null) recording.audio.pause();
  } else if (audioName === null) {
    recordingNote("The recording is not in this preview.");
  } else if (recording.audio === null) {
    const audio = document.createElement("audio");
    audio.src = audioName;
    useAudio(audio);
  }
  renderPage(page);
  return true;
}

function openPreview(inline) {
  const audioName = previewAudioName();
  window.sonaRender = (page) => renderPreview(page, audioName);
  let page;
  try {
    page = JSON.parse(inline.textContent);
  } catch {
    showState(STATES.unreadable);
    return;
  }
  renderPreview(page, audioName);
}

const inlinePage = document.getElementById("sona-page");
if (inlinePage === null) void openPublished();
else openPreview(inlinePage);
