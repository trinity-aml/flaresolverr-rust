(() => {
	const want = __TARGET__;

	const visible = (el) => {
		if (!el || !el.getBoundingClientRect) return false;
		const rect = el.getBoundingClientRect();
		const style = window.getComputedStyle(el);
		return rect.width > 0 && rect.height > 0 && style.display !== 'none' && style.visibility !== 'hidden' && style.opacity !== '0';
	};

	const matches = (el) => {
		if (!el || !el.getBoundingClientRect) return false;
		const rect = el.getBoundingClientRect();
		if ((el.tagName || '').toLowerCase() !== want.tag) return false;
		if (want.id && el.id !== want.id) return false;
		if (want.name && (el.getAttribute('name') || '') !== want.name) return false;
		if (want.title && (el.getAttribute('title') || '') !== want.title) return false;
		if (want.role && (el.getAttribute('role') || '') !== want.role) return false;
		if (want.ariaLabel && (el.getAttribute('aria-label') || '') !== want.ariaLabel) return false;
		if (want.className && (el.className || '') !== want.className) return false;
		return Math.abs(rect.left - want.left) < 2 &&
			Math.abs(rect.top - want.top) < 2 &&
			Math.abs(rect.width - want.width) < 2 &&
			Math.abs(rect.height - want.height) < 2;
	};

	const visited = new Set();
	const walk = (root) => {
		if (!root || visited.has(root) || !root.querySelectorAll) return null;
		visited.add(root);
		for (const el of root.querySelectorAll('*')) {
			const sr = el.fakeShadowRoot || el.shadowRoot;
			if (sr) {
				const found = walk(sr);
				if (found) return found;
			}
			if (!visible(el)) continue;
			if (matches(el)) return el;
		}
		return null;
	};

	const found = walk(document);
	if (!found || typeof found.focus !== 'function') return false;
	found.focus();
	return true;
})()
