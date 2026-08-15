import init from '/wasm/ferris_reader_web_flasher.js';

init().catch(() => {
  const action = document.querySelector('#flash-action');
  action.disabled = true;
  action.textContent = 'Installer unavailable';
  document.querySelector('#flash-state').textContent = 'LOAD ERROR';
  document.querySelector('#flash-message').textContent = 'The Rust installer could not load. Refresh the page or try again later.';
});
