# SPDX-License-Identifier: GPL-3.0-only
# Translation files for namtor-ui.
#
# Per-locale .po files live here (e.g. de.po, fr.po). The .pot template
# is generated from packaging/po/POTFILES.in via:
#
#   xgettext --language=Rust --keyword=tr --keyword=tr_args --from-code=UTF-8 \
#     --add-location=file --sort-by-file \
#     --package-name=namtor-ui --package-version=<version> \
#     -f packaging/po/POTFILES.in -o packaging/po/namtor-ui.pot
#
# (run from the repository root; needs gettext 0.24 or later for Rust). The
# app marks its strings with tr("…") and tr_args("… {} …", …), hence the two
# keywords. A string that reaches tr() through a variable is invisible to
# the extractor: keep literals at the call.
#
# To start a new locale:
#
#   msginit -i packaging/po/namtor-ui.pot -l <locale> -o packaging/po/<locale>.po
#
# Compiled .mo files are installed to /usr/share/locale/<locale>/LC_MESSAGES/
# by the distro packaging (PKGBUILD / spec / debian rules), not by
# install-manifest.toml — locale files are a distro-packaging concern,
# not a per-file manifest entry.
