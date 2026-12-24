include $(TOPDIR)/rules.mk

PKG_NAME:=luci-app-openlist-rs
# 版本单一来源：与 scripts/build-luci-package.sh / release-check.sh 共用 version 文件。
# 与二进制 core 版本解耦（core 通过 GitHub Releases latest 下载）。
PKG_VERSION:=$(shell cat $(CURDIR)/version 2>/dev/null || echo 0.1.0)
PKG_RELEASE:=1

PKG_LICENSE:=GPL-3.0-or-later
PKG_MAINTAINER:=OpenList-rs contributors

LUCI_TITLE:=LuCI support for OpenList-rs
LUCI_DEPENDS:=+luci-base +rpcd +jsonfilter +uclient-fetch +ca-bundle
LUCI_PKGARCH:=all

define Package/luci-app-openlist-rs/postinst
#!/bin/sh
[ -n "$${IPKG_INSTROOT:-}" ] && exit 0
rm -f /tmp/luci-indexcache* 2>/dev/null || true
rm -rf /tmp/luci-modulecache/* 2>/dev/null || true
if [ -d /www/luci-static/resources/view/openlist-rs ]; then
	find /www/luci-static/resources/view/openlist-rs -type f -name '*.js' -exec touch {} + 2>/dev/null || true
fi
if [ -x /etc/init.d/rpcd ]; then
	/etc/init.d/rpcd restart >/dev/null 2>&1 || true
fi
exit 0
endef

define Package/luci-app-openlist-rs/postrm
#!/bin/sh
[ -n "$${IPKG_INSTROOT:-}" ] && exit 0
rm -f /tmp/luci-indexcache* 2>/dev/null || true
rm -rf /tmp/luci-modulecache/* 2>/dev/null || true
if [ -x /etc/init.d/rpcd ]; then
	/etc/init.d/rpcd restart >/dev/null 2>&1 || true
fi
exit 0
endef

include $(TOPDIR)/feeds/luci/luci.mk

# call BuildPackage - OpenWrt buildroot signature
