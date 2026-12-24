'use strict';
'require view';
'require rpc';
'require ui';
'require poll';

var callStatus = rpc.declare({
	object: 'luci.openlistrs',
	method: 'status',
	expect: {}
});

var callCoreInstall = rpc.declare({
	object: 'luci.openlistrs',
	method: 'core_install',
	params: [ 'tag' ],
	expect: {}
});

var callCoreReinstall = rpc.declare({
	object: 'luci.openlistrs',
	method: 'core_reinstall',
	expect: {}
});

var callCoreUploadInstall = rpc.declare({
	object: 'luci.openlistrs',
	method: 'core_upload_install',
	params: [ 'path' ],
	expect: {}
});

var callCoreProgress = rpc.declare({
	object: 'luci.openlistrs',
	method: 'core_progress',
	expect: {}
});

var callCoreRemove = rpc.declare({
	object: 'luci.openlistrs',
	method: 'core_remove',
	params: [ 'remove_data_dir' ],
	expect: {}
});

var statusState = {};
var progressTimer = null;
var busy = false;

function valueOrDash(value) {
	if (value === null || value === undefined || value === '')
		return '-';
	return value;
}

function boolText(value) {
	return value ? _('Yes') : _('No');
}

function coreInstalled(status) {
	return !!(status && status.core && status.core.installed);
}

function serviceRunning(status) {
	return !!(status && status.service_status && status.service_status.running);
}

function renderRow(label, value, id) {
	var attrs = { 'class': 'td left' };
	if (id)
		attrs.id = id;

	return E('div', { 'class': 'tr' }, [
		E('div', { 'class': 'td left', 'style': 'width: 240px' }, label),
		E('div', attrs, valueOrDash(value))
	]);
}

function setText(id, value) {
	var node = document.getElementById(id);
	if (node)
		node.textContent = valueOrDash(value);
}

function refreshStatus() {
	return L.resolveDefault(callStatus(), {}).then(function(status) {
		statusState = status || {};
		var core = statusState.core || {};

		setText('openlist-core-installed', boolText(core.installed));
		setText('openlist-core-version', core.version);
		setText('openlist-core-target', core.target);
		setText('openlist-core-tag', core.tag);
		setText('openlist-core-binary', core.binary_path);
		setText('openlist-core-service', serviceRunning(statusState) ? _('Running') : _('Stopped'));
		refreshActionButtons();
	});
}

function callWithRpcTimeout(call, seconds) {
	var previousTimeout = L.env.rpctimeout;
	L.env.rpctimeout = seconds;

	return call().then(function(result) {
		if (previousTimeout === undefined)
			delete L.env.rpctimeout;
		else
			L.env.rpctimeout = previousTimeout;
		return result;
	}, function(err) {
		if (previousTimeout === undefined)
			delete L.env.rpctimeout;
		else
			L.env.rpctimeout = previousTimeout;
		throw err;
	});
}

function setProgress(text, busyState) {
	var node = document.getElementById('openlist-core-progress');
	if (!node)
		return;

	node.textContent = text || '';
	if (typeof busyState === 'boolean')
		busy = busyState;
}

function refreshProgress() {
	return L.resolveDefault(callCoreProgress(), null).then(function(result) {
		if (result && result.ok !== false)
			setProgress(result.text || '');
	});
}

function startProgress() {
	if (progressTimer !== null)
		return;
	// Clear the previous run's log when a new operation begins.
	setProgress(_('Starting core operation...'), true);
	progressTimer = window.setInterval(refreshProgress, 1000);
	refreshProgress();
}

function stopProgress() {
	if (progressTimer !== null) {
		window.clearInterval(progressTimer);
		progressTimer = null;
	}
	// Keep the final log visible; it is cleared at the start of the next operation.
	// Only reset the busy flag, do not touch the text.
	refreshProgress().then(function() {
		busy = false;
	});
}

function resultMessage(result, fallback) {
	if (!result || result.ok === false)
		return (result && (result.message || result.error)) || fallback;
	return result.message || fallback;
}

function runCoreAction(label, call, seconds) {
	if (busy) {
		ui.addNotification(null, E('p', {}, _('Another core operation is still running.')), 'info');
		return Promise.resolve();
	}

	ui.showModal(_('OpenList-rs Core'), [ E('p', {}, label) ]);
	startProgress();

	return callWithRpcTimeout(call, seconds || 300).then(function(result) {
		ui.hideModal();
		var failed = !result || result.ok === false;
		stopProgress();
		return refreshStatus().then(function() {
			if (failed)
				ui.addNotification(null, E('p', {}, resultMessage(result, _('Core operation failed'))), 'danger');
			else
				ui.addNotification(null, E('p', {}, resultMessage(result, _('Core operation completed.'))), 'info');
		});
	}).catch(function(err) {
		ui.hideModal();
		stopProgress();
		ui.addNotification(null, E('p', {}, err.message || String(err)), 'danger');
	});
}

function handleInstall() {
	var versionInput = document.getElementById('openlist-core-version-input');
	var tag = versionInput ? versionInput.value.trim() : '';
	return runCoreAction(_('Installing OpenList-rs core...'), function() {
		return callCoreInstall(tag || 'latest');
	}, 300);
}

function handleReinstall() {
	return runCoreAction(_('Repair reinstalling OpenList-rs core...'), callCoreReinstall, 300);
}

function handleUploadInstall() {
	var uploadPath = '/tmp/openlist-core-upload-%d-%d'.format(Date.now(), Math.floor(Math.random() * 1000000));

	return ui.uploadFile(uploadPath).then(function() {
		return runCoreAction(_('Installing uploaded OpenList-rs core...'), function() {
			return callCoreUploadInstall(uploadPath);
		}, 300);
	}).catch(function(err) {
		if (err && err.message && err.message.indexOf(_('Upload has been cancelled')) >= 0)
			return;
		ui.addNotification(null, E('p', {}, (err && err.message) || String(err)), 'danger');
	});
}

function checked(id) {
	var node = document.getElementById(id);
	return !!(node && node.checked);
}

function handleRemove() {
	return new Promise(function(resolve) {
		ui.showModal(_('Remove OpenList-rs Core'), [
			E('p', {}, _('Remove the OpenList-rs core binary from this device.')),
			E('p', { 'class': 'cbi-section-descr' },
				_('Settings are preserved. Data directory is only removed when selected below.')),
			E('div', { 'class': 'cbi-section' }, [
				E('label', { 'class': 'cbi-value' }, [
					E('input', {
						'id': 'openlist-remove-data',
						'type': 'checkbox',
						'style': 'margin-right: .5em;'
					}),
					_('Delete data directory'),
					E('div', { 'class': 'cbi-value-description' }, statusState.data_dir || _('Not available'))
				])
			]),
			E('div', { 'class': 'right' }, [
				E('button', {
					'class': 'btn cbi-button cbi-button-neutral',
					'type': 'button',
					'click': function(ev) {
						ev.preventDefault();
						ui.hideModal();
						resolve();
					}
				}, _('Cancel')),
				' ',
				E('button', {
					'class': 'btn cbi-button cbi-button-negative',
					'type': 'button',
					'click': function(ev) {
						ev.preventDefault();
						var removeData = checked('openlist-remove-data');
						ui.hideModal();
						resolve(runCoreAction(_('Removing OpenList-rs core...'), function() {
							return callCoreRemove(removeData);
						}, 120));
					}
				}, _('Confirm'))
			])
		]);
	});
}

function actionButton(label, handler, style) {
	return E('button', {
		'class': 'btn cbi-button cbi-button-%s'.format(style || 'neutral'),
		'type': 'button',
		'click': function(ev) {
			ev.preventDefault();
			return handler();
		}
	}, label);
}

function actionButtons(status) {
	if (coreInstalled(status)) {
		return [
			actionButton(_('Repair Reinstall'), handleReinstall, 'action'),
			actionButton(_('Upload Core'), handleUploadInstall, 'action'),
			actionButton(_('Remove Core'), handleRemove, 'negative')
		];
	}

	return [
		actionButton(_('Install Core'), handleInstall, 'positive'),
		actionButton(_('Upload Core'), handleUploadInstall, 'action')
	];
}

function refreshActionButtons() {
	var node = document.getElementById('openlist-core-actions');
	if (!node)
		return;

	while (node.firstChild)
		node.removeChild(node.firstChild);
	actionButtons(statusState).forEach(function(button) {
		node.appendChild(button);
	});
}

return view.extend({
	load: function() {
		return L.resolveDefault(callStatus(), {});
	},

	render: function(status) {
		statusState = status || {};
		var core = statusState.core || {};
		var rows = [
			renderRow(_('Installed'), boolText(core.installed), 'openlist-core-installed'),
			renderRow(_('Version'), core.version, 'openlist-core-version'),
			renderRow(_('Target'), core.target, 'openlist-core-target'),
			renderRow(_('Release tag'), core.tag, 'openlist-core-tag'),
			renderRow(_('Binary path'), core.binary_path, 'openlist-core-binary'),
			renderRow(_('Service status'), serviceRunning(statusState) ? _('Running') : _('Stopped'), 'openlist-core-service')
		];

		return E('div', { 'class': 'cbi-map' }, [
			E('h2', {}, _('OpenList-rs Core')),
			E('div', { 'class': 'cbi-map-descr' },
				_('Install or repair the OpenList-rs single-file binary.')),
			E('div', { 'class': 'cbi-section' }, [
				E('h3', {}, _('Core Status')),
				E('div', { 'class': 'table cbi-section-table' }, rows)
			]),
			E('div', { 'class': 'cbi-section' }, [
				E('h3', {}, _('Actions')),
				E('div', { 'class': 'cbi-section-descr' },
					_('LuCI downloads a musl release archive from GitHub Releases and verifies its SHA256 digest. You can also upload an official archive or a single openlist-rs binary for offline installation.')),
				E('div', { 'class': 'table cbi-section-table', 'style': 'margin-top: 1em;' }, [
					E('div', { 'class': 'tr' }, [
						E('div', { 'class': 'td left', 'style': 'width: 240px' }, _('Release tag')),
						E('div', { 'class': 'td left' }, E('input', {
							'id': 'openlist-core-version-input',
							'class': 'cbi-input-text',
							'type': 'text',
							'placeholder': _('latest')
						}))
					])
				]),
				E('div', {
					'id': 'openlist-core-actions',
					'class': 'cbi-button-row',
					'style': 'display: flex; flex-wrap: wrap; gap: .5em; margin-top: 1em;'
				}, actionButtons(statusState)),
				E('pre', {
					'id': 'openlist-core-progress',
					'style': 'min-height: 120px; max-height: 40vh; overflow: auto; margin-top: 1em; padding: 1em; background: #111; color: #ddd; white-space: pre-wrap; overflow-wrap: anywhere;'
				}, '')
			])
		]);
	},

	handleSaveApply: null,
	handleSave: null,
	handleReset: null
});
