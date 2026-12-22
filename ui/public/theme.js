(() => {
	try {
		const d = document.documentElement;
		const b = JSON.parse(localStorage.getItem('tsumikit-theme') || 'null');
		if (!b || typeof b !== 'object') return;
		const dark = matchMedia('(prefers-color-scheme: dark)').matches;
		const m = b.mode === 'auto' ? (dark ? 'dark' : 'light') : b.mode === 'light' ? 'light' : 'dark';
		if (typeof b[m] === 'string' && b[m]) d.setAttribute('data-theme', b[m]);
		d.setAttribute('data-mode', m);
	} catch {}
})();
