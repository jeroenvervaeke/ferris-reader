const reducedMotion = matchMedia('(prefers-reduced-motion: reduce)').matches;
const revealObserver = new IntersectionObserver(entries => {
  entries.forEach(entry => {
    if (!entry.isIntersecting) return;
    entry.target.classList.add('in-view');
    revealObserver.unobserve(entry.target);
  });
}, { threshold: .12 });
document.querySelectorAll('.reveal').forEach(element => revealObserver.observe(element));

const updateHero = () => {
  const progress = Math.min(1, Math.max(0, scrollY / (innerHeight * .72)));
  document.documentElement.style.setProperty('--hero-progress', progress.toFixed(3));
};
addEventListener('scroll', updateHero, { passive: true });
updateHero();

const previewSection = new URLSearchParams(location.search).get('view');
const requestedSection = previewSection || location.hash.slice(1);
if (requestedSection) {
  document.querySelectorAll('.reveal').forEach(element => element.classList.add('in-view'));
  if (previewSection) document.body.dataset.preview = previewSection;
  const scrollToSection = () => {
    const target = document.getElementById(requestedSection);
    if (!target) return;
    document.documentElement.style.scrollBehavior = 'auto';
    scrollTo(0, target.offsetTop);
    document.documentElement.style.scrollBehavior = '';
  };
  requestAnimationFrame(scrollToSection);
  addEventListener('load', scrollToSection, { once: true });
}

document.querySelector('.connect-button').addEventListener('click', event => {
  event.currentTarget.textContent = 'Prototype only';
  document.querySelector('.flasher-message').textContent = 'The production design will request Web Serial only after the safety check and explicit consent.';
});

const decodeRoute = [338, 413, 488, 563, 638, 713, 263, 188, 38, 788, 863];
const routeKeyframes = decodeRoute.slice(0, -1).map((x, index) => ({
  t: index * 24,
  s: [x, 45, 0],
  e: [decodeRoute[index + 1], 45, 0],
  i: { x: .5, y: 1 },
  o: { x: .5, y: 0 }
}));
routeKeyframes.push({ t: (decodeRoute.length - 1) * 24, s: [decodeRoute.at(-1), 45, 0] });

const lottieData = {
  v: '5.13.0', fr: 60, ip: 0, op: 264, w: 900, h: 90, nm: 'background decode route', ddd: 0, assets: [],
  layers: [{
    ddd: 0, ind: 1, ty: 4, nm: 'active decode slice', sr: 1,
    ks: {
      o: { a: 1, k: [{ t: 0, s: [0] }, { t: 8, s: [100] }, { t: 248, s: [100] }, { t: 264, s: [0] }] },
      r: { a: 0, k: 0 },
      p: { a: 1, k: routeKeyframes },
      a: { a: 0, k: [0, 0, 0] }, s: { a: 0, k: [100, 100, 100] }
    },
    ao: 0,
    shapes: [{ ty: 'gr', it: [
      { d: 1, ty: 'el', s: { a: 0, k: [12, 12] }, p: { a: 0, k: [0, 0] }, nm: 'active slice' },
      { ty: 'fl', c: { a: 0, k: [1, .42, .14, 1] }, o: { a: 0, k: 100 }, r: 1 },
      { ty: 'tr', p: { a: 0, k: [0, 0] }, a: { a: 0, k: [0, 0] }, s: { a: 0, k: [100, 100] }, r: { a: 0, k: 0 }, o: { a: 0, k: 100 }, sk: { a: 0, k: 0 }, sa: { a: 0, k: 0 } }
    ], nm: 'active slice group' }], ip: 0, op: 264, st: 0, bm: 0
  }]
};

const loadLottie = () => {
  if (!window.lottie || reducedMotion) return;
  window.lottie.loadAnimation({
    container: document.querySelector('#lottie-flow'),
    renderer: 'svg',
    loop: true,
    autoplay: true,
    animationData: lottieData,
    rendererSettings: { preserveAspectRatio: 'none' }
  });
};
if (document.readyState === 'complete') loadLottie();
else addEventListener('load', loadLottie, { once: true });
