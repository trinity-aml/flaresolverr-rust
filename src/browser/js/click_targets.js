(() => {
	const results = [];
	const visited = new Set();

	const pushTarget = (el, kind) => {
		if (!el || !el.getBoundingClientRect) return;
		const rect = el.getBoundingClientRect();
		const style = window.getComputedStyle(el);
		const text = kind === 'input' ? (el.value || '') : (el.innerText || el.textContent || '');
		const tag = (el.tagName || '').toLowerCase();
		results.push({
			kind,
			tag,
			type: el.getAttribute ? (el.getAttribute('type') || '') : '',
			text: (text || '').trim(),
			id: el.id || '',
			name: el.getAttribute ? (el.getAttribute('name') || '') : '',
			title: el.getAttribute ? (el.getAttribute('title') || '') : '',
			ariaLabel: el.getAttribute ? (el.getAttribute('aria-label') || '') : '',
			role: el.getAttribute ? (el.getAttribute('role') || '') : '',
			ariaChecked: el.getAttribute ? (el.getAttribute('aria-checked') || '') : '',
			className: typeof el.className === 'string' ? el.className : '',
			tabIndex: typeof el.tabIndex === 'number' ? el.tabIndex : -1,
			disabled: !!el.disabled || (el.getAttribute && el.getAttribute('aria-disabled') === 'true'),
			src: kind === 'iframe' ? (el.src || (el.getAttribute && el.getAttribute('src')) || '') : '',
			left: rect.left,
			top: rect.top,
			width: rect.width,
			height: rect.height,
			visible: rect.width > 0 && rect.height > 0 && style.display !== 'none' && style.visibility !== 'hidden' && style.opacity !== '0'
		});
	};

	const walk = (root) => {
		if (!root || visited.has(root) || !root.querySelectorAll) return;
		visited.add(root);
		for (const el of root.querySelectorAll('*')) {
			const sr = el.fakeShadowRoot || el.shadowRoot;
			if (sr) walk(sr);
			const tag = (el.tagName || '').toLowerCase();
			if (tag === 'iframe' || tag === 'button' || tag === 'input' || tag === 'textarea' || tag === 'select') {
				pushTarget(el, tag);
				continue;
			}
			if (tag === 'a' && el.href) {
				pushTarget(el, 'anchor');
				continue;
			}
			if (typeof el.tabIndex === 'number' && el.tabIndex >= 0) {
				pushTarget(el, 'tabindex');
				continue;
			}
			if (el.getAttribute && el.getAttribute('role') === 'button') {
				pushTarget(el, 'role_button');
			}
		}
	};

	walk(document);
	return results;
})()
