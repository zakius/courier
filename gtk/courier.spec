# Packs the programs that cargo already built in gtk/target/release (.github/workflows/build.yml):
#   rpmbuild -bb gtk/courier.spec --define "version 0.1.2" --define "_topdir $PWD/rpm" --define "src $PWD/gtk"
# rpmbuild adds the Requires on the GTK, WebKitGTK and dav1d libraries from the binaries.
Name:           courier
Version:        %{version}
Release:        1
Summary:        Unofficial Messenger client for the Linux desktop
License:        AGPL-3.0-or-later
URL:            https://github.com/zakius/courier
ExclusiveArch:  x86_64
# Courier needs GTK 4.18 or later, which the library Requires don't say
Requires:       gtk4 >= 4.18
%global debug_package %{nil}
%global source_date_epoch_from_changelog 0

%description
Mask Grimoire Courier is an unofficial Messenger client for the Linux desktop,
built with GTK 4.

%install
install -Dm755 %{src}/target/release/courier %{buildroot}%{_bindir}/courier
install -Dm755 %{src}/target/release/courier-login %{buildroot}%{_bindir}/courier-login
install -Dm644 -t %{buildroot}%{_datadir}/applications %{src}/data/io.github.zakius.courier.desktop %{src}/data/io.github.zakius.courier.login.desktop
install -Dm644 -t %{buildroot}%{_datadir}/icons/hicolor/scalable/apps %{src}/data/io.github.zakius.courier.svg
# the release entry gets this build's version and today's date
mkdir -p %{buildroot}%{_metainfodir}
sed -e 's/@VERSION@/%{version}/' -e "s/@DATE@/$(date -u +%%F)/" %{src}/data/io.github.zakius.courier.metainfo.xml > %{buildroot}%{_metainfodir}/io.github.zakius.courier.metainfo.xml
install -Dm644 -t %{buildroot}%{_licensedir}/courier %{src}/../LICENSE
install -Dm644 -t %{buildroot}%{_docdir}/courier %{src}/../README.md

%files
%{_bindir}/courier
%{_bindir}/courier-login
%{_datadir}/applications/io.github.zakius.courier.desktop
%{_datadir}/applications/io.github.zakius.courier.login.desktop
%{_datadir}/icons/hicolor/scalable/apps/io.github.zakius.courier.svg
%{_metainfodir}/io.github.zakius.courier.metainfo.xml
%doc %{_docdir}/courier/README.md
%license %{_licensedir}/courier/LICENSE
