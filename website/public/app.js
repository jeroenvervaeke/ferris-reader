const revealObserver = new IntersectionObserver(entries => {
  entries.forEach(entry => {
    if (!entry.isIntersecting) return;
    entry.target.classList.add('in-view');
    revealObserver.unobserve(entry.target);
  });
}, { threshold: .12 });
document.querySelectorAll('.reveal').forEach(element => revealObserver.observe(element));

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
