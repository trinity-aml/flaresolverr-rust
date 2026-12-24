(() => {
	const el = document.activeElement;
	if (!el) return '';
	const bits = [el.tagName || '', el.id ? ('#' + el.id) : '', el.getAttribute ? (el.getAttribute('name') || '') : ''];
	return bits.filter(Boolean).join(' ');
})()
