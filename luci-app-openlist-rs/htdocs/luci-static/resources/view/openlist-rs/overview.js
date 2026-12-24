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

var serviceCalls = {
	start: rpc.declare({ object: 'luci.openlistrs', method: 'service_start', expect: {} }),
	stop: rpc.declare({ object: 'luci.openlistrs', method: 'service_stop', expect: {} }),
	restart: rpc.declare({ object: 'luci.openlistrs', method: 'service_restart', expect: {} }),
	enable: rpc.declare({ object: 'luci.openlistrs', method: 'service_enable', expect: {} }),
	disable: rpc.declare({ object: 'luci.openlistrs', method: 'service_disable', expect: {} })
};

var statusState = {};
var serviceActionsKey = null;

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

function serviceEnabled(status) {
	return !!(status && status.service_status && status.service_status.enabled);
}

function statusBadge(text, good) {
	return E('span', {
		'class': good ? 'label label-success' : 'label label-warning'
	}, text);
}

function serviceStatusBadge(status) {
	return serviceRunning(status) ? statusBadge(_('Running'), true) : statusBadge(_('Stopped'), false);
}

function browserWebuiUrl(status) {
	var raw = status && status.webui && status.webui.url;
	if (!raw)
		return '';

	try {
		var url = new URL(raw, window.location.href);
		if (!(status && status.webui && status.webui.local_only) &&
			(url.hostname === '127.0.0.1' || url.hostname === '0.0.0.0' || url.hostname === '::') &&
			window.location.hostname)
			url.hostname = window.location.hostname;
		url.pathname = url.pathname || '/';
		url.search = '';
		url.hash = '';
		return url.toString();
	}
	catch (e) {
		return raw;
	}
}

function webuiHint(status) {
	if (!coreInstalled(status))
		return _('Install the OpenList-rs core before opening WebUI.');
	if (!serviceRunning(status))
		return _('Start the OpenList-rs service before opening WebUI.');
	if (status && status.webui && status.webui.local_only)
		return _('WebUI listens on loopback only. Configure a LAN-reachable listen address, or use an SSH tunnel.');
	return '';
}

function webuiEntry(status) {
	var url = browserWebuiUrl(status);
	var hint = webuiHint(status);
	var button;

	if (!url || hint) {
		button = E('button', {
			'class': 'btn cbi-button cbi-button-neutral',
			'type': 'button',
			'disabled': 'disabled',
			'title': hint || _('WebUI is not available')
		}, _('Open WebUI'));
	}
	else {
		button = E('a', {
			'class': 'btn cbi-button cbi-button-action',
			'href': url,
			'target': '_blank',
			'rel': 'noopener'
		}, _('Open WebUI'));
	}

	return E('div', {
		'style': 'display: flex; flex-wrap: wrap; gap: .75em; align-items: center;'
	}, [
		button,
		hint ? E('span', { 'class': 'cbi-value-description' }, hint) : ''
	]);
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

function coreSummary(status) {
	var core = status && status.core ? status.core : {};
	var parts = [];

	parts.push(core.installed ? _('Installed') : _('Not installed'));
	if (core.version)
		parts.push(core.version);
	if (core.target)
		parts.push(core.target);
	if (core.tag)
		parts.push(core.tag);

	return parts.join(' · ');
}

function setNodeContent(node, value) {
	while (node.firstChild)
		node.removeChild(node.firstChild);

	if (value && value.nodeType)
		node.appendChild(value);
	else
		node.textContent = valueOrDash(value);
}

function blockedActionMessage(action, status) {
	if (!coreInstalled(status))
		return _('Install the OpenList-rs core before using service controls.');
	if (action === 'start' && serviceRunning(status))
		return _('OpenList-rs is already running.');
	if (action === 'stop' && !serviceRunning(status))
		return _('OpenList-rs is already stopped.');
	if (action === 'enable' && serviceEnabled(status))
		return _('OpenList-rs is already enabled on boot.');
	if (action === 'disable' && !serviceEnabled(status))
		return _('OpenList-rs is already disabled on boot.');
	return null;
}

function refreshStatus() {
	return L.resolveDefault(callStatus(), {}).then(function(status) {
		statusState = status || {};

		var fields = {
			'openlist-core': coreSummary(statusState),
			'openlist-service-running': serviceStatusBadge(statusState),
			'openlist-service-enabled': boolText(serviceEnabled(statusState)),
			'openlist-webui': webuiEntry(statusState),
			'openlist-addr': statusState.addr,
			'openlist-port': statusState.port,
			'openlist-data-dir': statusState.data_dir
		};

		Object.keys(fields).forEach(function(id) {
			var node = document.getElementById(id);
			if (node)
				setNodeContent(node, fields[id]);
		});

		updateServiceActions(statusState);
	});
}

function handleServiceAction(action) {
	var call = serviceCalls[action];
	if (!call)
		return;

	var blocked = blockedActionMessage(action, statusState);
	if (blocked) {
		ui.addNotification(null, E('p', {}, blocked), 'info');
		return refreshStatus();
	}

	ui.showModal(_('OpenList-rs'), [ E('p', {}, _('Applying service action...')) ]);

	return L.resolveDefault(call(), null).then(function(result) {
		ui.hideModal();
		if (!result || result.ok === false) {
			ui.addNotification(null, E('p', {}, (result && (result.message || result.error)) || _('Service action failed')), 'danger');
			return;
		}
		return refreshStatus().then(function() {
			ui.addNotification(null, E('p', {}, _('Service action completed.')), 'info');
		});
	}).catch(function(err) {
		ui.hideModal();
		ui.addNotification(null, E('p', {}, err.message || String(err)), 'danger');
	});
}

function actionButton(label, action, style, id) {
	return E('button', {
		'id': id,
		'class': 'btn cbi-button cbi-button-%s'.format(style || 'neutral'),
		'type': 'button',
		'click': function(ev) {
			ev.preventDefault();
			return handleServiceAction(action);
		}
	}, label);
}

function disabledActionButton(label, hint, id) {
	return E('button', {
		'id': id,
		'class': 'btn cbi-button cbi-button-neutral',
		'type': 'button',
		'disabled': 'disabled',
		'title': hint
	}, label);
}

function serviceActionButtons(status) {
	if (!coreInstalled(status)) {
		var hint = _('Install the OpenList-rs core before using service controls.');
		return [
			disabledActionButton(_('Start'), hint, 'openlist-service-start'),
			disabledActionButton(_('Enable'), hint, 'openlist-service-enable'),
			E('a', {
				'class': 'btn cbi-button cbi-button-action',
				'href': L.url('admin/services/openlist-rs/core')
			}, _('Install Core'))
		];
	}

	var actions = [];
	if (serviceRunning(status)) {
		actions.push(actionButton(_('Stop'), 'stop', 'negative', 'openlist-service-stop'));
		actions.push(actionButton(_('Restart'), 'restart', 'action', 'openlist-service-restart'));
	}
	else {
		actions.push(actionButton(_('Start'), 'start', 'positive', 'openlist-service-start'));
	}

	if (serviceEnabled(status))
		actions.push(actionButton(_('Disable'), 'disable', 'neutral', 'openlist-service-disable'));
	else
		actions.push(actionButton(_('Enable'), 'enable', 'positive', 'openlist-service-enable'));

	return actions;
}

function serviceActionStateKey(status) {
	return '%s:%s:%s'.format(
		coreInstalled(status) ? 'core' : 'missing-core',
		serviceRunning(status) ? 'running' : 'stopped',
		serviceEnabled(status) ? 'enabled' : 'disabled');
}

function updateServiceActions(status) {
	var node = document.getElementById('openlist-service-actions');
	if (!node)
		return;

	var nextKey = serviceActionStateKey(status);
	if (nextKey === serviceActionsKey)
		return;

	serviceActionsKey = nextKey;
	while (node.firstChild)
		node.removeChild(node.firstChild);

	serviceActionButtons(status).forEach(function(button) {
		node.appendChild(button);
	});
}

return view.extend({
	load: function() {
		return L.resolveDefault(callStatus(), {
			ok: false,
			error: _('Unable to query OpenList-rs status')
		});
	},

	render: function(status) {
		statusState = status || {};

		var rows = [
			renderRow(_('Core'), coreSummary(status), 'openlist-core'),
			renderRow(_('Service status'), serviceStatusBadge(status), 'openlist-service-running'),
			renderRow(_('Start on boot'), boolText(serviceEnabled(status)), 'openlist-service-enabled'),
			renderRow(_('WebUI'), webuiEntry(status), 'openlist-webui'),
			renderRow(_('Listen address'), status.addr, 'openlist-addr'),
			renderRow(_('Port'), status.port, 'openlist-port'),
			renderRow(_('Data directory'), status.data_dir, 'openlist-data-dir')
		];

		if (status.error)
			rows.push(renderRow(_('Error'), status.error));

		serviceActionsKey = serviceActionStateKey(statusState);
		poll.add(refreshStatus, 5);

		return E('div', { 'class': 'cbi-map' }, [
			E('h2', {}, _('OpenList-rs')),
			E('div', { 'class': 'cbi-map-descr' },
				_('Manage the OpenList-rs runtime, service, configuration and logs from LuCI.')),
			E('div', { 'class': 'cbi-section' }, [
				E('h3', {}, _('Overview')),
				E('div', { 'class': 'table cbi-section-table' }, rows)
			]),
			E('div', { 'class': 'cbi-section' }, [
				E('h3', {}, _('Service')),
				E('div', { 'class': 'cbi-section-descr' },
					_('Control the OpenWrt init service for OpenList-rs.')),
				E('div', {
					'id': 'openlist-service-actions',
					'class': 'cbi-button-row',
					'style': 'display: flex; flex-wrap: wrap; gap: .5em;'
				}, serviceActionButtons(statusState))
			])
		]);
	},

	handleSaveApply: null,
	handleSave: null,
	handleReset: null
});
