'use strict';
'require view';
'require rpc';
'require ui';

var callConfigRead = rpc.declare({
	object: 'luci.openlistrs',
	method: 'config_read',
	expect: {}
});

var callConfigSave = rpc.declare({
	object: 'luci.openlistrs',
	method: 'config_save',
	params: [ 'addr', 'port', 'data_dir', 'restart' ],
	expect: {}
});

function valueOrDash(value) {
	if (value === null || value === undefined || value === '')
		return '-';
	return value;
}

function field(id) {
	var node = document.getElementById(id);
	return node ? node.value.trim() : '';
}

function checked(id) {
	var node = document.getElementById(id);
	return !!(node && node.checked);
}

function row(label, input, description) {
	return E('div', { 'class': 'cbi-value' }, [
		E('label', { 'class': 'cbi-value-title' }, label),
		E('div', { 'class': 'cbi-value-field' }, [
			input,
			description ? E('div', { 'class': 'cbi-value-description' }, description) : ''
		])
	]);
}

function setStatus(message, danger) {
	var node = document.getElementById('openlist-config-status');
	if (!node)
		return;
	node.textContent = message || '';
	node.className = danger ? 'alert-message error' : 'alert-message info';
}

function saveConfig(restart) {
	var addr = field('openlist-config-addr');
	var port = field('openlist-config-port');
	var dataDir = field('openlist-config-data-dir');

	if (!addr || !port || !dataDir) {
		setStatus(_('Listen address, port and data directory are required.'), true);
		return Promise.resolve();
	}

	ui.showModal(_('OpenList-rs'), [
		E('p', {}, restart ? _('Saving and restarting service...') : _('Saving configuration...'))
	]);

	return L.resolveDefault(callConfigSave(addr, port, dataDir, restart), null).then(function(result) {
		ui.hideModal();
		if (!result || result.ok === false) {
			setStatus((result && (result.message || result.error)) || _('Failed to save configuration'), true);
			return;
		}
		setStatus(result.message || _('Configuration saved.'), false);
	}).catch(function(err) {
		ui.hideModal();
		setStatus(err.message || String(err), true);
	});
}

return view.extend({
	load: function() {
		return L.resolveDefault(callConfigRead(), {});
	},

	render: function(config) {
		config = config || {};

		return E('div', { 'class': 'cbi-map' }, [
			E('h2', {}, _('OpenList-rs Configuration')),
			E('div', { 'class': 'cbi-map-descr' },
				_('Runtime settings are passed to openlist-rs as -a, -p and -d command line options.')),
			E('div', { 'class': 'cbi-section' }, [
				E('div', { 'class': 'table cbi-section-table' }, [
					E('div', { 'class': 'tr' }, [
						E('div', { 'class': 'td left', 'style': 'width: 240px' }, _('Current WebUI URL')),
						E('div', { 'class': 'td left' }, valueOrDash(config.webui_url))
					])
				]),
				row(_('Listen address'), E('input', {
					'id': 'openlist-config-addr',
					'class': 'cbi-input-text',
					'type': 'text',
					'value': config.addr || '0.0.0.0'
				}), _('Use 0.0.0.0 to listen on all interfaces, or 127.0.0.1 for local access only.')),
				row(_('Port'), E('input', {
					'id': 'openlist-config-port',
					'class': 'cbi-input-text',
					'type': 'text',
					'value': config.port || '5244'
				}), _('A number from 1 to 65535.')),
				row(_('Data directory'), E('input', {
					'id': 'openlist-config-data-dir',
					'class': 'cbi-input-text',
					'type': 'text',
					'value': config.data_dir || '/etc/openlist-rs'
				}), _('Contains openlist.redb and openlist.key. Keep both files together when backing up.')),
				E('div', {
					'class': 'cbi-button-row',
					'style': 'display: flex; flex-wrap: wrap; gap: .5em; margin-top: 1em;'
				}, [
					E('button', {
						'class': 'btn cbi-button cbi-button-positive',
						'type': 'button',
						'click': function(ev) {
							ev.preventDefault();
							return saveConfig(false);
						}
					}, _('Save')),
					E('button', {
						'class': 'btn cbi-button cbi-button-action',
						'type': 'button',
						'click': function(ev) {
							ev.preventDefault();
							return saveConfig(true);
						}
					}, _('Save & Restart'))
				]),
				E('div', { 'id': 'openlist-config-status', 'style': 'margin-top: 1em;' })
			])
		]);
	},

	handleSaveApply: null,
	handleSave: null,
	handleReset: null
});
