const revealObserver = new IntersectionObserver(entries => {
  entries.forEach(entry => {
    if (!entry.isIntersecting) return;
    entry.target.classList.add('in-view');
    revealObserver.unobserve(entry.target);
  });
}, { threshold: .12 });
document.querySelectorAll('.reveal').forEach(element => revealObserver.observe(element));

const siteNav = document.querySelector('.site-nav');
const navToggle = document.querySelector('#nav-toggle');
const primaryNav = document.querySelector('#primary-nav');
const setNavOpen = open => {
  siteNav.classList.toggle('nav-open', open);
  navToggle.setAttribute('aria-expanded', String(open));
};
navToggle.addEventListener('click', () => setNavOpen(navToggle.getAttribute('aria-expanded') !== 'true'));
primaryNav.querySelectorAll('a').forEach(link => link.addEventListener('click', () => setNavOpen(false)));
addEventListener('keydown', event => {
  if (event.key === 'Escape' && navToggle.getAttribute('aria-expanded') === 'true') {
    setNavOpen(false);
    navToggle.focus();
  }
});

const previewSection = new URLSearchParams(location.search).get('view');
const requestedSection = previewSection || location.hash.slice(1);
if (requestedSection) {
  document.querySelectorAll('.reveal').forEach(element => element.classList.add('in-view'));
  if (previewSection) document.body.dataset.preview = previewSection;
  const scrollToSection = () => {
    const target = document.getElementById(requestedSection);
    if (!target) return;
    document.documentElement.classList.add('instant-scroll');
    scrollTo(0, target.offsetTop);
    document.documentElement.classList.remove('instant-scroll');
  };
  requestAnimationFrame(scrollToSection);
  addEventListener('load', scrollToSection, { once: true });
}
