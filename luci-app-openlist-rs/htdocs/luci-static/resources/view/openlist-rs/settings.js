'use strict';
'require view';
'require rpc';
'require ui';

var callSettingsRead = rpc.declare({
	object: 'luci.openlistrs',
	method: 'settings_read',
	expect: {}
});

var callSettingsSave = rpc.declare({
	object: 'luci.openlistrs',
	method: 'settings_save',
	params: [
		'core_repository',
		'download_proxy',
		'download_mirror',
		'github_token',
		'clear_download_proxy',
		'clear_download_mirror',
		'clear_github_token',
		'log_syslog'
	],
	expect: {}
});

function field(id) {
	var node = document.getElementById(id);
	return node ? node.value.trim() : '';
}

function checked(id) {
	var node = document.getElementById(id);
	return !!(node && node.checked);
}

function row(label, input) {
	return E('div', { 'class': 'tr' }, [
		E('div', { 'class': 'td left', 'style': 'width: 240px' }, label),
		E('div', { 'class': 'td left' }, input)
	]);
}

function textInput(id, value, password, placeholder) {
	return E('input', {
		'id': id,
		'class': 'cbi-input-text',
		'type': password ? 'password' : 'text',
		'value': value || '',
		'placeholder': placeholder || null
	});
}

function setStatus(message, danger) {
	var node = document.getElementById('openlist-settings-status');
	if (!node)
		return;
	node.textContent = message || '';
	node.className = danger ? 'alert-message error' : 'alert-message info';
}

function setDescription(id, message) {
	var node = document.getElementById(id);
	if (node)
		node.textContent = message || '';
}

function setClearOptionVisible(id, visible) {
	var row = document.getElementById('%s-row'.format(id));
	var input = document.getElementById(id);

	if (row)
		row.style.display = visible ? 'block' : 'none';
	if (input)
		input.checked = false;
}

function clearOption(id, label, enabled) {
	return E('label', {
		'id': '%s-row'.format(id),
		'style': 'display: %s; margin-top: .35em;'.format(enabled ? 'block' : 'none')
	}, [
		E('input', {
			'id': id,
			'type': 'checkbox',
			'style': 'margin-right: .5em;'
		}),
		label
	]);
}

function secretSettingInput(input, descriptionId, description, clearId, clearLabel, clearEnabled) {
	return E('div', {}, [
		input,
		E('div', {
			'id': descriptionId,
			'class': 'cbi-value-description'
		}, description),
		clearOption(clearId, clearLabel, clearEnabled)
	]);
}

function proxyDescription() {
	return _('Format: http://host:port, https://host:port, socks5://host:port or socks5h://host:port. Use http://user:pass@host:port when authentication is required. curl must be installed to use a download proxy.');
}

function mirrorDescription() {
	return _('Optional URL prefix for GitHub download acceleration, e.g. https://ghfast.top/ . Release archives are fetched through this prefix while SHA256 checksums always come from GitHub directly.');
}

function saveSettings() {
	ui.showModal(_('OpenList-rs'), [ E('p', {}, _('Saving settings...')) ]);

	return L.resolveDefault(callSettingsSave(
		field('openlist-setting-core-repository') || '',
		field('openlist-setting-download-proxy'),
		field('openlist-setting-download-mirror'),
		field('openlist-setting-github-token'),
		checked('openlist-setting-clear-download-proxy'),
		checked('openlist-setting-clear-download-mirror'),
		checked('openlist-setting-clear-github-token'),
		checked('openlist-setting-log-syslog') ? '1' : '0'
	), null).then(function(result) {
		ui.hideModal();
		if (!result || result.ok === false) {
			setStatus((result && (result.message || result.error)) || _('Failed to save settings'), true);
			return;
		}

		setStatus(_('Settings saved.'), false);
		var token = document.getElementById('openlist-setting-github-token');
		if (token)
			token.value = '';
		var clearProxy = document.getElementById('openlist-setting-clear-download-proxy');
		if (clearProxy)
			clearProxy.checked = false;
		var clearMirror = document.getElementById('openlist-setting-clear-download-mirror');
		if (clearMirror)
			clearMirror.checked = false;
		var clearToken = document.getElementById('openlist-setting-clear-github-token');
		if (clearToken)
			clearToken.checked = false;

		setClearOptionVisible('openlist-setting-clear-download-proxy', result.download_proxy_set);
		setClearOptionVisible('openlist-setting-clear-download-mirror', result.download_mirror_set);
		setClearOptionVisible('openlist-setting-clear-github-token', result.github_token_set);
		setDescription('openlist-setting-github-token-description',
			result.github_token_set ? _('A token is currently configured. Enter a new value to replace it.') : _('Optional. The token is never shown after saving.'));
	}).catch(function(err) {
		ui.hideModal();
		setStatus(err.message || String(err), true);
	});
}

return view.extend({
	load: function() {
		return L.resolveDefault(callSettingsRead(), {});
	},

	render: function(settings) {
		settings = settings || {};

		return E('div', { 'class': 'cbi-map' }, [
			E('h2', {}, _('OpenList-rs Settings')),
			E('div', { 'class': 'cbi-map-descr' },
				_('Configure the release source, download options and logging for the LuCI app.')),
			E('div', { 'class': 'cbi-section' }, [
				E('div', { 'class': 'table cbi-section-table' }, [
					row(_('Core repository'), textInput('openlist-setting-core-repository',
						settings.core_repository || '')),
					row(_('Write to system log'), E('div', {}, [
						E('input', {
							'id': 'openlist-setting-log-syslog',
							'type': 'checkbox',
							'checked': settings.log_syslog !== false ? 'checked' : null
						}),
						E('div', { 'class': 'cbi-value-description' },
							_('When disabled, the LuCI log page no longer shows new runtime logs. Restart OpenList-rs after changing this setting.'))
					])),
					row(_('Download proxy'), secretSettingInput(
						textInput('openlist-setting-download-proxy', settings.download_proxy || '', false, _('Example: http://127.0.0.1:7890')),
						'openlist-setting-download-proxy-description',
						proxyDescription(),
						'openlist-setting-clear-download-proxy',
						_('Clear configured download proxy'),
						settings.download_proxy_set)),
					row(_('Download mirror'), secretSettingInput(
						textInput('openlist-setting-download-mirror', settings.download_mirror || '', false, _('Example: https://ghfast.top/')),
						'openlist-setting-download-mirror-description',
						mirrorDescription(),
						'openlist-setting-clear-download-mirror',
						_('Clear configured download mirror'),
						settings.download_mirror_set)),
					row(_('GitHub token'), secretSettingInput(
						textInput('openlist-setting-github-token', '', true),
						'openlist-setting-github-token-description',
						settings.github_token_set ? _('A token is currently configured. Enter a new value to replace it.') : _('Optional. The token is never shown after saving.'),
						'openlist-setting-clear-github-token',
						_('Clear configured GitHub token'),
						settings.github_token_set))
				]),
				E('div', { 'class': 'cbi-button-row' }, [
					E('button', {
						'class': 'btn cbi-button cbi-button-positive',
						'type': 'button',
						'click': function(ev) {
							ev.preventDefault();
							return saveSettings();
						}
					}, _('Save Settings'))
				]),
				E('div', { 'id': 'openlist-settings-status', 'style': 'margin-top: 1em;' })
			])
		]);
	},

	handleSaveApply: null,
	handleSave: null,
	handleReset: null
});
