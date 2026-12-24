(() => {
	let el = document.getElementById('__flaresolverr-focus');
	if (!el) {
		el = document.createElement('button');
		el.id = '__flaresolverr-focus';
		el.style.position = 'fixed';
		el.style.top = '0';
		el.style.left = '0';
		document.body.prepend(el);
	}
	el.focus();
	return true;
})()
