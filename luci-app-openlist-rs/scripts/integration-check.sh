#!/bin/sh

set -eu

tar_has_member() {
	tar -tzf "$1" | awk -v member="$2" '
		{
			path = $0;
			sub(/^\.\//, "", path);
			sub(/\/$/, "", path);
			if (path == member)
				found = 1;
		}
		END { exit found ? 0 : 1 }
	'
}

tar_member_contains() {
	tar -xOzf "$1" "$2" 2>/dev/null | grep -q "$3"
}

apk_data_has_checksum() {
	gzip -dc "$1" | grep -q 'APK-TOOLS.checksum.SHA1='
}

tar_nested_has_member() {
	outer="$1"
	inner="$2"
	member="$3"
	nested="$(mktemp "${TMPDIR:-/tmp}/luci-app-openlist-rs-nested.XXXXXX")"
	if ! tar -xOf "$outer" "$inner" > "$nested" 2>/dev/null &&
		! tar -xOf "$outer" "./$inner" > "$nested" 2>/dev/null; then
		rm -f "$nested"
		return 1
	fi

	if tar -tzf "$nested" | awk -v member="$member" '
		{
			path = $0;
			sub(/^\.\//, "", path);
			if (path == member)
				found = 1;
		}
		END { exit found ? 0 : 1 }
	'; then
		rm -f "$nested"
		return 0
	fi

	rm -f "$nested"
	return 1
}

DIST_DIR="$(mktemp -d "${TMPDIR:-/tmp}/luci-app-openlist-rs-dist.XXXXXX")"
scripts/build-luci-package.sh 0.1.0 "$DIST_DIR" >/dev/null

IPK="$DIST_DIR/luci-app-openlist-rs_0.1.0-r1_all.ipk"
APK="$DIST_DIR/luci-app-openlist-rs_0.1.0-r1_all.apk"
I18N_IPK="$DIST_DIR/luci-i18n-openlist-rs-zh-cn_0.1.0-r1_all.ipk"
I18N_APK="$DIST_DIR/luci-i18n-openlist-rs-zh-cn_0.1.0-r1_all.apk"

tar_has_member "$IPK" control.tar.gz
tar_has_member "$IPK" data.tar.gz
tar_nested_has_member "$IPK" control.tar.gz postinst
tar_nested_has_member "$IPK" control.tar.gz postrm
tar_nested_has_member "$IPK" data.tar.gz etc/init.d/openlist-rs
tar_nested_has_member "$IPK" data.tar.gz etc/config/openlist-rs
tar_nested_has_member "$IPK" data.tar.gz usr/libexec/rpcd/luci.openlistrs
tar_nested_has_member "$IPK" data.tar.gz usr/share/luci/menu.d/luci-app-openlist-rs.json
tar_nested_has_member "$IPK" data.tar.gz usr/share/rpcd/acl.d/luci-app-openlist-rs.json
tar_nested_has_member "$IPK" data.tar.gz usr/share/openlist-rs/targets.json
tar_nested_has_member "$IPK" data.tar.gz www/luci-static/resources/view/openlist-rs/overview.js

tar_has_member "$I18N_IPK" control.tar.gz
tar_has_member "$I18N_IPK" data.tar.gz
tar_nested_has_member "$I18N_IPK" data.tar.gz usr/lib/lua/luci/i18n/openlist-rs.zh-cn.lmo

tar_has_member "$APK" .PKGINFO
tar_member_contains "$APK" .PKGINFO '^arch = noarch$'
tar_member_contains "$APK" .PKGINFO '^datahash = [0-9a-f][0-9a-f]*$'
apk_data_has_checksum "$APK"
tar_has_member "$APK" etc/config
tar_has_member "$APK" usr/share/luci/menu.d
tar_has_member "$APK" www/luci-static/resources/view/openlist-rs
tar_has_member "$APK" usr/libexec/rpcd/luci.openlistrs
tar_has_member "$APK" etc/init.d/openlist-rs
tar_has_member "$APK" .post-install
tar_has_member "$APK" .post-upgrade
tar_has_member "$APK" .post-deinstall

tar_has_member "$I18N_APK" .PKGINFO
tar_member_contains "$I18N_APK" .PKGINFO '^arch = noarch$'
apk_data_has_checksum "$I18N_APK"
tar_has_member "$I18N_APK" usr/lib/lua/luci/i18n/openlist-rs.zh-cn.lmo

test -s "$DIST_DIR/sha256sums.txt"

rm -rf "$DIST_DIR"
printf 'integration checks passed\n'
