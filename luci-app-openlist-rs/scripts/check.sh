#!/bin/sh

set -eu

VIEWS='htdocs/luci-static/resources/view/openlist-rs'
RPC="$PWD/root/usr/libexec/rpcd/luci.openlistrs"
TARGETS="$PWD/root/usr/share/openlist-rs/targets.json"

node -e "for (const f of ['overview','core','config','logs','settings']) new Function(require('fs').readFileSync('$VIEWS/' + f + '.js','utf8'));"
node -e "for (const f of ['root/usr/share/luci/menu.d/luci-app-openlist-rs.json','root/usr/share/rpcd/acl.d/luci-app-openlist-rs.json','$TARGETS']) JSON.parse(require('fs').readFileSync(f,'utf8'));"

node <<'NODE'
const fs = require('fs');
const viewDir = 'htdocs/luci-static/resources/view/openlist-rs';
const required = new Set();
for (const name of ['overview', 'core', 'config', 'logs', 'settings']) {
	const source = fs.readFileSync(`${viewDir}/${name}.js`, 'utf8');
	const re = /_\(\s*(['"])((?:\\.|[^\\])*?)\1\s*\)/g;
	let match;
	while ((match = re.exec(source)))
		required.add(Function(`return ${match[1]}${match[2]}${match[1]}`)());
}

const menu = JSON.parse(fs.readFileSync('root/usr/share/luci/menu.d/luci-app-openlist-rs.json', 'utf8'));
const views = new Set();
for (const entry of Object.values(menu)) {
	if (entry.title)
		required.add(entry.title);
	if (entry.action && entry.action.type === 'view')
		views.add(entry.action.path);
}
for (const path of views) {
	if (!fs.existsSync(`${viewDir}/${path.split('/').pop()}.js`)) {
		console.error(`menu view has no matching JS file: ${path}`);
		process.exit(1);
	}
}

function poIds(file) {
	const ids = new Set();
	const content = fs.readFileSync(file, 'utf8');
	const re = /^msgid "((?:\\.|[^"\\])*)"$/mg;
	let match;
	while ((match = re.exec(content))) {
		const id = JSON.parse(`"${match[1]}"`);
		if (id)
			ids.add(id);
	}
	return ids;
}

const pot = poIds('po/templates/openlist-rs.pot');
const zh = poIds('po/zh_Hans/openlist-rs.po');
const failures = [];
for (const [label, ids] of [['POT', pot], ['zh_Hans PO', zh]]) {
	for (const id of [...required].sort()) {
		if (!ids.has(id))
			failures.push(`${label} missing msgid: ${id}`);
	}
}
for (const id of [...pot].sort()) {
	if (!required.has(id))
		failures.push(`POT stale msgid: ${id}`);
}
if (failures.length) {
	console.error(failures.join('\n'));
	process.exit(1);
}
NODE

for script in scripts/po2lmo.mjs scripts/strip-tar-eof.mjs scripts/write-apk-data-tar.mjs scripts/write-ar-archive.mjs; do
	node --check "$script"
done

LMO="$(mktemp "${TMPDIR:-/tmp}/openlist-rs.zh-cn.XXXXXX.lmo")"
node scripts/po2lmo.mjs po/zh_Hans/openlist-rs.po "$LMO"
test -s "$LMO"
rm -f "$LMO"
if command -v msgfmt >/dev/null 2>&1; then
	msgfmt --check po/zh_Hans/openlist-rs.po -o /dev/null
fi

for script in root/usr/libexec/rpcd/luci.openlistrs root/etc/init.d/openlist-rs scripts/build-luci-package.sh scripts/integration-check.sh scripts/release-check.sh scripts/check.sh; do
	sh -n "$script"
done

node <<'NODE'
const { execFileSync } = require('child_process');
const rpc = 'root/usr/libexec/rpcd/luci.openlistrs';
const list = JSON.parse(execFileSync(rpc, ['list'], { encoding: 'utf8' }));
const acl = JSON.parse(require('fs').readFileSync('root/usr/share/rpcd/acl.d/luci-app-openlist-rs.json', 'utf8'))['luci-app-openlist-rs'];
const read = acl.read.ubus['luci.openlistrs'];
const write = acl.write.ubus['luci.openlistrs'];
const failures = [];
for (const method of [...read, ...write]) {
	if (!(method in list))
		failures.push(`ACL references unknown method: ${method}`);
}
for (const method of Object.keys(list)) {
	if (!read.includes(method) && !write.includes(method))
		failures.push(`method missing from ACL: ${method}`);
}
if (write.includes('status') || read.includes('settings_save'))
	failures.push('read/write ACL methods are misclassified');
if (failures.length) {
	console.error(failures.join('\n'));
	process.exit(1);
}
NODE

json_ok() {
	node -e "const v=JSON.parse(require('fs').readFileSync(0,'utf8')); if (!($1)) process.exit(1);"
}

OPENLIST_TARGETS_FILE="$TARGETS" "$RPC" list | json_ok "'status' in v && 'core_install' in v && 'core_reinstall' in v && 'core_upload_install' in v && 'core_progress' in v && 'core_remove' in v && 'logs_recent' in v && 'settings_read' in v && 'settings_save' in v && 'config_save' in v"
OPENLIST_TARGETS_FILE="$TARGETS" "$RPC" call status | json_ok "v.ok === true && v.core.installed === false && typeof v.webui.url === 'string' && typeof v.webui.local_only === 'boolean' && typeof v.port === 'string'"
OPENLIST_TARGETS_FILE="$TARGETS" "$RPC" call config_read | json_ok "v.ok === true && v.addr === '0.0.0.0' && v.port === '5244' && v.data_dir === '/etc/openlist-rs'"
OPENLIST_TARGETS_FILE="$TARGETS" "$RPC" call settings_read | json_ok "v.ok === true && v.core_repository === '' && v.github_token === '' && v.github_token_set === false"
printf '%s' '{"limit":"20"}' | "$RPC" call logs_recent | json_ok "v.ok === true && v.source === 'logread' && Array.isArray(v.lines)"

printf '%s' '{"addr":"bad addr","port":"5244","data_dir":"/etc/openlist-rs"}' | "$RPC" call config_save | json_ok "v.ok === false && v.code === 'invalid_addr'"
printf '%s' '{"addr":"0.0.0.0","port":"70000","data_dir":"/etc/openlist-rs"}' | "$RPC" call config_save | json_ok "v.ok === false && v.code === 'invalid_port'"
printf '%s' '{"addr":"0.0.0.0","port":"5244","data_dir":"/etc"}' | "$RPC" call config_save | json_ok "v.ok === false && v.code === 'invalid_data_dir'"
# valid_data_dir 直接单测：/etc 仅放行本应用目录，其余 /etc/* 必须拒绝。
(
	set -- list
	. "$RPC" >/dev/null 2>&1
	valid_data_dir /etc/openlist-rs
	valid_data_dir /mnt/sdb1/openlist-rs
	! valid_data_dir /etc
	! valid_data_dir /etc/init.d
	! valid_data_dir /var/lib/openlist-rs/../openlist-rs
	! valid_data_dir 'data'
)
printf '%s' '{"path":"/etc/passwd"}' | "$RPC" call core_upload_install | json_ok "v.ok === false && v.code === 'invalid_upload_path'"
printf '%s' '{"tag":"../evil"}' | "$RPC" call core_install | json_ok "v.ok === false && v.code === 'invalid_tag'"
"$RPC" call core_reinstall | json_ok "v.ok === false && v.code === 'core_not_installed'"

# Non-string JSON values must parse even when they are not the last field.
(
	set -- list
	. "$RPC" >/dev/null 2>&1
	test "$(input_bool restart '{"restart":true,"addr":"127.0.0.1"}')" = "1"
	test "$(input_bool restart '{"restart":false,"addr":"127.0.0.1"}')" = "0"
)

# Upload accepts any non-empty file (no ELF magic check); rejects empty files.
UPLOAD_TEST_DIR="$(mktemp -d "${TMPDIR:-/tmp}/openlist-upload-test.XXXXXX")"
UPLOAD_OK="$(mktemp /tmp/openlist-core-upload-check.XXXXXX)"
printf 'any-non-empty-content' > "$UPLOAD_OK"
printf '{"path":"%s"}' "$UPLOAD_OK" |
	OPENLIST_BIN_PATH="$UPLOAD_TEST_DIR/bin" TMPDIR="$UPLOAD_TEST_DIR" "$RPC" call core_upload_install |
	json_ok "v.ok === true"
UPLOAD_EMPTY="$(mktemp /tmp/openlist-core-upload-check.XXXXXX)"
: > "$UPLOAD_EMPTY"
printf '{"path":"%s"}' "$UPLOAD_EMPTY" |
	OPENLIST_BIN_PATH="$UPLOAD_TEST_DIR/bin" TMPDIR="$UPLOAD_TEST_DIR" "$RPC" call core_upload_install |
	json_ok "v.ok === false && v.code === 'invalid_upload_path'"
rm -f "$UPLOAD_OK" "$UPLOAD_EMPTY"
rm -rf "$UPLOAD_TEST_DIR"

FAKE_UCI_DIR="$(mktemp -d "${TMPDIR:-/tmp}/openlist-fake-uci.XXXXXX")"
FAKE_UCI_STATE="$FAKE_UCI_DIR/state"
cat > "$FAKE_UCI_DIR/uci" <<'EOF'
#!/bin/sh
set -eu
[ "${1:-}" = "-q" ] && shift
CMD="${1:-}"
shift || true
STATE="${FAKE_UCI_STATE:?}"
case "$CMD" in
	get)
		[ -f "$STATE" ] || exit 1
		grep -F "$1=" "$STATE" | tail -n 1 | sed 's/^[^=]*=//' || exit 1
		;;
	set)
		ASSIGNMENT="${1:-}"
		KEY="${ASSIGNMENT%%=*}"
		VALUE="${ASSIGNMENT#*=}"
		TMP_STATE="$STATE.tmp"
		if [ -f "$STATE" ]; then
			grep -F -v "$KEY=" "$STATE" > "$TMP_STATE" || true
		else
			: > "$TMP_STATE"
		fi
		printf '%s=%s\n' "$KEY" "$VALUE" >> "$TMP_STATE"
		mv "$TMP_STATE" "$STATE"
		;;
	delete)
		KEY="${1:-}"
		if [ -f "$STATE" ]; then
			grep -F -v "$KEY=" "$STATE" > "$STATE.tmp" || true
			mv "$STATE.tmp" "$STATE"
		fi
		;;
	commit)
		exit 0
		;;
	*)
		exit 1
		;;
esac
EOF
chmod 755 "$FAKE_UCI_DIR/uci"

printf '%s' '{"addr":"127.0.0.1","port":"8080","data_dir":"/etc/openlist-rs"}' |
	PATH="$FAKE_UCI_DIR:$PATH" FAKE_UCI_STATE="$FAKE_UCI_STATE" "$RPC" call config_save |
	json_ok "v.ok === true && v.restart === 'not_requested'"
grep -q 'openlist-rs.main.addr=127.0.0.1' "$FAKE_UCI_STATE"
grep -q 'openlist-rs.main.port=8080' "$FAKE_UCI_STATE"
printf '%s' '{"core_repository":"example/repo","download_proxy":"http://user:pass@example.invalid:8080","github_token":"github-secret-token"}' |
	PATH="$FAKE_UCI_DIR:$PATH" FAKE_UCI_STATE="$FAKE_UCI_STATE" "$RPC" call settings_save |
	json_ok "v.ok === true && v.github_token === '' && v.download_proxy_set === true && v.github_token_set === true && JSON.stringify(v).indexOf('github-secret-token') === -1"
printf '%s' '{"clear_download_proxy":"true","clear_github_token":"true"}' |
	PATH="$FAKE_UCI_DIR:$PATH" FAKE_UCI_STATE="$FAKE_UCI_STATE" "$RPC" call settings_save |
	json_ok "v.ok === true && v.download_proxy_set === false && v.github_token_set === false"
printf '%s' '{"log_syslog":"invalid"}' |
	PATH="$FAKE_UCI_DIR:$PATH" FAKE_UCI_STATE="$FAKE_UCI_STATE" "$RPC" call settings_save |
	json_ok "v.ok === false && v.code === 'invalid_log_syslog'"

# Download mirror: invalid scheme rejected, valid value saved with trailing slash.
printf '%s' '{"download_mirror":"ftp://bad.example/"}' |
	PATH="$FAKE_UCI_DIR:$PATH" FAKE_UCI_STATE="$FAKE_UCI_STATE" "$RPC" call settings_save |
	json_ok "v.ok === false && v.code === 'invalid_download_mirror'"
printf '%s' '{"download_mirror":"https://ghfast.top"}' |
	PATH="$FAKE_UCI_DIR:$PATH" FAKE_UCI_STATE="$FAKE_UCI_STATE" "$RPC" call settings_save |
	json_ok "v.ok === true && v.download_mirror === 'https://ghfast.top/' && v.download_mirror_set === true"
grep -q 'download_mirror=https://ghfast.top/' "$FAKE_UCI_STATE"
printf '%s' '{"clear_download_mirror":"true"}' |
	PATH="$FAKE_UCI_DIR:$PATH" FAKE_UCI_STATE="$FAKE_UCI_STATE" "$RPC" call settings_save |
	json_ok "v.ok === true && v.download_mirror_set === false"

# IPv6 listen addresses must produce a bracketed WebUI URL.
printf '%s' '{"addr":"::1","port":"5244","data_dir":"/etc/openlist-rs"}' |
	PATH="$FAKE_UCI_DIR:$PATH" FAKE_UCI_STATE="$FAKE_UCI_STATE" "$RPC" call config_save |
	json_ok "v.ok === true"
PATH="$FAKE_UCI_DIR:$PATH" FAKE_UCI_STATE="$FAKE_UCI_STATE" "$RPC" call config_read |
	json_ok "v.ok === true && v.webui_url === 'http://[::1]:5244/' && v.local_only === true"
rm -rf "$FAKE_UCI_DIR"

printf 'checks passed\n'
