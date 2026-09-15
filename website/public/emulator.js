// The live emulator's shell. The Rust core owns no clock, so this script
// plays the firmware shell's roles: boot splash, dwell heartbeat, wall clock,
// inactivity sleep, and pumping background decoding between frames (see
// crates/ferris-emulator/src/main.rs for the same loop with host threads).

const BOOT_SPLASH_MS = 800;
const HEARTBEAT_MS = 10_000;
const LONG_PRESS_MS = 600;
// Public-domain technical books from the shared test-book corpus
// (testdata/books, served under /library; provenance in its README).
// `name` is the file name on the emulated SD card's root.
const LIBRARY = [
  { file: 'pg54221.epub', name: 'Bottone - Induction Coils.epub' },
  { file: 'pg6934.epub', name: 'Collins - Radio Hand Book.epub' },
  { file: 'pg30155-images.epub', name: 'Einstein - Relativity.epub' },
  { file: 'pg20848.epub', name: 'McPherson - Chemistry.epub' },
];
// Opened right after boot so the demo starts on a page, not a menu.
const OPEN_AT_START = 'Einstein - Relativity.epub';
const KEYS = {
  ArrowLeft: 'left', ArrowRight: 'right', ArrowUp: 'up', ArrowDown: 'down',
  Enter: 'confirm', Backspace: 'back', Escape: 'back', p: 'power', P: 'power',
};

const section = document.querySelector('#emulator');
const launch = document.querySelector('#emulator-launch');
const device = document.querySelector('#emulator-device');
const poster = document.querySelector('#emulator-poster');
const canvas = document.querySelector('#emulator-screen');
const overlay = document.querySelector('#emulator-overlay');
const status = document.querySelector('#emulator-status');
const activity = document.querySelector('#emulator-activity');
const refresh = document.querySelector('#emulator-refresh');
const fullscreen = document.querySelector('#emulator-fullscreen');
const upload = document.querySelector('#emulator-upload');
const uploadButton = document.querySelector('#emulator-upload-button');

let emulator = null;
let painted = -1;
let pumping = false;
let lastInput = Date.now();

const setStatus = (text, failed = false) => {
  status.textContent = text;
  overlay.hidden = !text;
  overlay.classList.toggle('failed', failed);
};

const megabytes = bytes => `${(bytes / 1_000_000).toFixed(1)} MB`;

// Downloads one file while reporting cumulative progress, so a slow
// connection sees the multi-megabyte library arrive rather than a stall.
const download = async (path, progress) => {
  const response = await fetch(`library/${path}`);
  if (!response.ok) throw new Error(`${path}: HTTP ${response.status}`);
  const chunks = [];
  const reader = response.body.getReader();
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    chunks.push(value);
    progress(value.length);
  }
  const bytes = new Uint8Array(chunks.reduce((total, chunk) => total + chunk.length, 0));
  let offset = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, offset);
    offset += chunk.length;
  }
  return bytes;
};

const loadLibrary = async SdCard => {
  const card = new SdCard();
  let received = 0;
  const report = () => setStatus(`Loading library… ${megabytes(received)}`);
  report();
  const books = await Promise.all(LIBRARY.map(book => download(book.file, length => {
    received += length;
    report();
  })));
  books.forEach((bytes, index) => card.put(`/${LIBRARY[index].name}`, bytes));
  return card;
};

const paint = () => {
  const frames = emulator.frame_count();
  if (frames === painted) return;
  painted = frames;
  const width = emulator.width();
  const height = emulator.height();
  const rgba = emulator.frame_rgba();
  const pixels = new Uint8ClampedArray(rgba.buffer, rgba.byteOffset, rgba.length);
  canvas.getContext('2d').putImageData(new ImageData(pixels, width, height), 0, 0);
  activity.textContent = emulator.is_sleeping() ? 'sleeping' : emulator.activity();
  refresh.textContent = emulator.last_refresh();
};

// Background decoding runs in time-budgeted batches: each slice is sized
// for the ESP32 (microseconds here), so one slice per macrotask would pay
// the browser's >=4 ms nested-timer clamp thousands of times per book. A
// batch runs slices for about one device frame, then yields through a
// MessageChannel, which is not clamped, so input still lands between batches.
const PUMP_BUDGET_MS = 12;
const yieldChannel = new MessageChannel();
const pump = () => {
  pumping = false;
  const deadline = performance.now() + PUMP_BUDGET_MS;
  while (emulator.has_background_work() && performance.now() < deadline) {
    emulator.step_background();
  }
  if (emulator.has_background_work()) schedulePump();
  paint();
};
yieldChannel.port1.onmessage = pump;
const schedulePump = () => {
  if (pumping) return;
  pumping = true;
  yieldChannel.port2.postMessage(null);
};

const feedClock = () => {
  const now = new Date();
  emulator.set_clock(now.getHours(), now.getMinutes());
  paint();
};

const heartbeat = () => {
  const timeout = emulator.inactivity_timeout_ms();
  if (timeout != null && !emulator.is_sleeping() && Date.now() - lastInput >= timeout) {
    emulator.sleep_for_inactivity();
  }
  emulator.tick();
  feedClock();
};

const input = (button, long) => {
  if (!emulator) return;
  lastInput = Date.now();
  if (long) emulator.long_press(button);
  else emulator.press(button);
  paint();
  schedulePump();
};

const wireButtons = () => {
  device.classList.remove('idle');
  for (const key of section.querySelectorAll('[data-button]')) {
    key.tabIndex = 0;
    key.removeAttribute('aria-disabled');
    let timer = null;
    let held = false;
    // No pointer capture: a pointer that leaves the key cancels the press,
    // so releasing elsewhere neither taps nor long-presses.
    const cancel = () => {
      clearTimeout(timer);
      timer = null;
    };
    key.addEventListener('pointerdown', event => {
      if (event.button !== 0) return;
      held = false;
      timer = setTimeout(() => {
        held = true;
        input(key.dataset.button, true);
      }, LONG_PRESS_MS);
    });
    key.addEventListener('pointerup', () => {
      if (timer === null) return;
      cancel();
      if (!held) input(key.dataset.button, false);
    });
    key.addEventListener('pointerleave', cancel);
    key.addEventListener('pointercancel', cancel);
    key.addEventListener('keydown', event => {
      if (event.key !== 'Enter' && event.key !== ' ') return;
      event.preventDefault();
      input(key.dataset.button, event.shiftKey);
    });
  }
  // Keyboard shortcuts only while the device has focus, so arrow keys keep
  // scrolling the rest of the page.
  device.addEventListener('keydown', event => {
    const button = KEYS[event.key];
    if (!button || event.target.dataset.button) return;
    event.preventDefault();
    input(button, event.shiftKey);
  });
};

let starting = null;

// A visitor's own books: written onto the running card's root and opened
// straight away (the last one chosen). They never leave the browser.
const addBooks = async files => {
  if (!files.length) return;
  if (!emulator) {
    await (starting ??= start());
    if (!emulator) return;
  }
  let opened = null;
  for (const file of files) {
    const path = `/${file.name.replaceAll('/', '_')}`;
    if (emulator.add_book(path, new Uint8Array(await file.arrayBuffer()))) opened = path;
  }
  if (opened !== null && !emulator.open_book(opened)) {
    setStatus(`${opened.slice(1)} is not a book the reader lists (.epub, .txt, .md).`, true);
  }
  lastInput = Date.now();
  paint();
  schedulePump();
};

const start = async () => {
  launch.disabled = true;
  launch.textContent = 'Starting…';
  try {
    if (typeof WebAssembly !== 'object') throw new Error('this browser cannot run WebAssembly');
    setStatus('Loading emulator…');
    const wasm = await import('/wasm/ferris_reader_web_emulator.js');
    await wasm.default();
    const card = await loadLibrary(wasm.SdCard);
    setStatus('Booting…');
    emulator = new wasm.WebEmulator(card);
    canvas.width = emulator.width();
    canvas.height = emulator.height();
    poster.hidden = true;
    canvas.hidden = false;
    fullscreen.hidden = !document.fullscreenEnabled;
    paint();
    wireButtons();
    device.focus({ preventScroll: true });
    setInterval(heartbeat, HEARTBEAT_MS);
    // Last, so any failure above leaves the Retry control visible.
    setStatus('');
    launch.hidden = true;
    // The splash stays up for the firmware's boot delay; `start` resolves
    // only once the device is on a page, so a queued upload lands after it.
    await new Promise(resolve => setTimeout(resolve, BOOT_SPLASH_MS));
    emulator.finish_boot();
    feedClock();
    emulator.open_library_entry(LIBRARY.findIndex(book => book.name === OPEN_AT_START));
    paint();
    schedulePump();
  } catch (error) {
    setStatus(`The emulator could not start: ${error.message || error}.`, true);
    launch.disabled = false;
    launch.textContent = 'Retry';
  }
};

launch.addEventListener('click', () => { starting = start(); });
// A real button forwarding to the hidden input: label activation of a
// display:none file input is not honoured by every browser.
uploadButton.addEventListener('click', () => upload.click());
upload.addEventListener('change', async () => {
  const files = [...upload.files];
  upload.value = '';
  await addBooks(files);
});
fullscreen.addEventListener('click', () => {
  const window_ = document.querySelector('#emulator-window');
  if (document.fullscreenElement) document.exitFullscreen();
  else window_.requestFullscreen().then(() => device.focus({ preventScroll: true }));
});
