(() => {
	const safeDefine = (obj, prop, getter) => {
		if (!obj) return;
		try {
			Object.defineProperty(obj, prop, { get: getter, configurable: true });
		} catch (_) {}
	};

	try {
		Object.defineProperty(window, 'navigator', {
			value: new Proxy(navigator, {
				has: (target, key) => (key === 'webdriver' ? false : key in target),
				get: (target, key) => {
					if (key === 'webdriver') return false;
					const value = target[key];
					return typeof value === 'function' ? value.bind(target) : value;
				},
			}),
			configurable: true,
		});
	} catch (_) {}

	safeDefine(navigator, 'maxTouchPoints', () => 0);
	safeDefine(navigator, 'hardwareConcurrency', () => 8);
	safeDefine(navigator, 'deviceMemory', () => 8);
	if (navigator.connection) {
		safeDefine(navigator.connection, 'rtt', () => 100);
		safeDefine(navigator.connection, 'downlink', () => 10);
		safeDefine(navigator.connection, 'effectiveType', () => '4g');
	}
	// Only a browser that reports no languages gets some. A real list matches the
	// Accept-Language header. It is read here, before the property is replaced: a
	// getter that reads the property it defines recurses until the stack ends.
	let nativeLanguages = null;
	try {
		const list = navigator.languages;
		if (list && list.length) nativeLanguages = Array.prototype.slice.call(list);
	} catch (_) {}
	if (!nativeLanguages) {
		safeDefine(navigator, 'languages', () => ['en-US', 'en']);
	}

	// PluginArray / MimeTypeArray — mimic real Chrome PDF plugins so that
	// CF fingerprinting sees proper Plugin objects (not a number array).
	try {
		const makeMime = (type, suffixes, description) => {
			const mime = Object.create(MimeType.prototype);
			Object.defineProperty(mime, 'type', { get: () => type });
			Object.defineProperty(mime, 'suffixes', { get: () => suffixes });
			Object.defineProperty(mime, 'description', { get: () => description });
			return mime;
		};
		const makePlugin = (name, filename, description, mimes) => {
			const plugin = Object.create(Plugin.prototype);
			Object.defineProperty(plugin, 'name', { get: () => name });
			Object.defineProperty(plugin, 'filename', { get: () => filename });
			Object.defineProperty(plugin, 'description', { get: () => description });
			Object.defineProperty(plugin, 'length', { get: () => mimes.length });
			for (let i = 0; i < mimes.length; i++) {
				Object.defineProperty(plugin, i, { get: () => mimes[i] });
				Object.defineProperty(plugin, mimes[i].type, { get: () => mimes[i] });
				Object.defineProperty(mimes[i], 'enabledPlugin', { get: () => plugin });
			}
			return plugin;
		};
		const pdfMime = makeMime('application/pdf', 'pdf', 'Portable Document Format');
		const pluginPdfMime = makeMime('application/x-google-chrome-pdf', 'pdf', 'Portable Document Format');
		const pdfViewer = makePlugin('PDF Viewer', 'internal-pdf-viewer', 'Portable Document Format', [pdfMime, pluginPdfMime]);
		const chromePdf = makePlugin('Chrome PDF Viewer', 'internal-pdf-viewer', 'Portable Document Format', [pdfMime, pluginPdfMime]);
		const chromiumPdf = makePlugin('Chromium PDF Viewer', 'internal-pdf-viewer', 'Portable Document Format', [pdfMime, pluginPdfMime]);
		const microsoftEdgePdf = makePlugin('Microsoft Edge PDF Viewer', 'internal-pdf-viewer', 'Portable Document Format', [pdfMime, pluginPdfMime]);
		const webkitPdf = makePlugin('WebKit built-in PDF', 'internal-pdf-viewer', 'Portable Document Format', [pdfMime, pluginPdfMime]);
		const plugins = [pdfViewer, chromePdf, chromiumPdf, microsoftEdgePdf, webkitPdf];
		const pluginArray = Object.create(PluginArray.prototype);
		Object.defineProperty(pluginArray, 'length', { get: () => plugins.length });
		for (let i = 0; i < plugins.length; i++) {
			Object.defineProperty(pluginArray, i, { get: () => plugins[i] });
			Object.defineProperty(pluginArray, plugins[i].name, { get: () => plugins[i] });
		}
		pluginArray.item = (i) => plugins[i] || null;
		pluginArray.namedItem = (name) => plugins.find(p => p.name === name) || null;
		pluginArray.refresh = () => {};
		safeDefine(navigator, 'plugins', () => pluginArray);

		const mimes = [pdfMime, pluginPdfMime];
		const mimeArray = Object.create(MimeTypeArray.prototype);
		Object.defineProperty(mimeArray, 'length', { get: () => mimes.length });
		for (let i = 0; i < mimes.length; i++) {
			Object.defineProperty(mimeArray, i, { get: () => mimes[i] });
			Object.defineProperty(mimeArray, mimes[i].type, { get: () => mimes[i] });
		}
		mimeArray.item = (i) => mimes[i] || null;
		mimeArray.namedItem = (name) => mimes.find(m => m.type === name) || null;
		safeDefine(navigator, 'mimeTypes', () => mimeArray);
	} catch (_) {}

	// Canvas fingerprint: inject tiny, deterministic-per-document noise into
	// getImageData so CF can't get a stable canvas hash from our browser.
	try {
		const noisify = (canvas, context) => {
			if (!context || typeof context.getImageData !== 'function') return;
			const orig = context.getImageData;
			const seed = (Math.random() * 1e6) | 0;
			context.getImageData = function(x, y, w, h) {
				const img = orig.apply(this, arguments);
				const data = img.data;
				for (let i = 0; i < data.length; i += 4) {
					const v = (seed + i) & 0x7;
					data[i] = data[i] ^ (v & 1);
					data[i+1] = data[i+1] ^ ((v >> 1) & 1);
					data[i+2] = data[i+2] ^ ((v >> 2) & 1);
				}
				return img;
			};
		};
		const origGetContext = HTMLCanvasElement.prototype.getContext;
		HTMLCanvasElement.prototype.getContext = function(type) {
			const ctx = origGetContext.apply(this, arguments);
			if (type === '2d') noisify(this, ctx);
			return ctx;
		};
		const origToDataURL = HTMLCanvasElement.prototype.toDataURL;
		HTMLCanvasElement.prototype.toDataURL = function() {
			try {
				const ctx = this.getContext('2d');
				if (ctx) noisify(this, ctx);
			} catch (_) {}
			return origToDataURL.apply(this, arguments);
		};
	} catch (_) {}

	// WebGL: override renderer/vendor unmasked values to look like a real
	// Intel UHD Graphics rig instead of headless SwiftShader/LLVM.
	try {
		const patchGL = (proto) => {
			if (!proto || !proto.getParameter) return;
			const orig = proto.getParameter;
			proto.getParameter = function(parameter) {
				// UNMASKED_VENDOR_WEBGL = 0x9245
				if (parameter === 0x9245) return 'Intel Inc.';
				// UNMASKED_RENDERER_WEBGL = 0x9246
				if (parameter === 0x9246) return 'Intel(R) UHD Graphics 630';
				return orig.apply(this, arguments);
			};
		};
		if (typeof WebGLRenderingContext !== 'undefined') patchGL(WebGLRenderingContext.prototype);
		if (typeof WebGL2RenderingContext !== 'undefined') patchGL(WebGL2RenderingContext.prototype);
	} catch (_) {}

	// AudioContext fingerprint noise
	try {
		if (typeof AnalyserNode !== 'undefined') {
			const orig = AnalyserNode.prototype.getFloatFrequencyData;
			AnalyserNode.prototype.getFloatFrequencyData = function(array) {
				orig.apply(this, arguments);
				for (let i = 0; i < array.length; i++) {
					array[i] = array[i] + (Math.random() - 0.5) * 1e-7;
				}
			};
		}
	} catch (_) {}

	window.chrome = window.chrome || {
		app: { isInstalled: false, InstallState: { DISABLED: 'disabled', INSTALLED: 'installed', NOT_INSTALLED: 'not_installed' }, RunningState: { CANNOT_RUN: 'cannot_run', READY_TO_RUN: 'ready_to_run', RUNNING: 'running' } },
		runtime: { OnInstalledReason: {}, OnRestartRequiredReason: {}, PlatformArch: {}, PlatformNaclArch: {}, PlatformOs: {}, RequestUpdateCheckStatus: {} },
		csi: () => ({ onloadT: Date.now(), startE: Date.now(), pageT: 0, tran: 15 }),
		loadTimes: () => ({ requestTime: Date.now() / 1000, startLoadTime: Date.now() / 1000, commitLoadTime: Date.now() / 1000, finishDocumentLoadTime: Date.now() / 1000, finishLoadTime: Date.now() / 1000, firstPaintTime: Date.now() / 1000, firstPaintAfterLoadTime: 0, navigationType: 'Other', wasFetchedViaSpdy: true, wasNpnNegotiated: true, npnNegotiatedProtocol: 'h2', wasAlternateProtocolAvailable: false, connectionInfo: 'h2' }),
	};
	if (!window.Notification) {
		window.Notification = { permission: 'default' };
	}
	if (navigator.permissions && navigator.permissions.query) {
		const originalQuery = navigator.permissions.query.bind(navigator.permissions);
		navigator.permissions.__proto__.query = (parameters) =>
			parameters && parameters.name === 'notifications'
				? Promise.resolve({ state: window.Notification.permission })
				: originalQuery(parameters);
	}
})();
