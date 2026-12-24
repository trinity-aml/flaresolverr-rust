(() => {
	// Cloudflare's own name for the settings of its challenge script. It is
	// neither translated nor obfuscated, and it is gone once the page clears.
	try { if (typeof window._cf_chl_opt !== 'undefined') return true; } catch (_) {}
	if (__TITLES__.includes((document.title || '').trim().toLowerCase())) return true;
	if (document.querySelector(__SELECTORS__)) return true;
	// A page may embed Turnstile in a form of its own. The field stays there
	// for good, so what counts is whether it still waits for a token.
	return Array.from(document.querySelectorAll(__TURNSTILE__)).some((el) => !el.value);
})()
