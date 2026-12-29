# Optional Linux/KF6 plugins. No KDE dependency in the Rust client.
BUILD ?= ../target/dolphin
QMAKE ?= qmake6
MOC ?= $(shell $(QMAKE) -query QT_HOST_LIBEXECS)/moc
PLUGINS ?= $(shell $(QMAKE) -query QT_INSTALL_PLUGINS)/kf6
KF6 ?= /usr/include/KF6
ICONS ?= /usr/share/icons/hicolor/scalable/emblems
QT_CFLAGS := $(shell pkg-config --cflags Qt6Widgets)
QT_LIBS := $(shell pkg-config --libs Qt6Widgets)
KDE_HEADERS := $(KF6) $(addprefix $(KF6)/,KIO KIOCore KIOWidgets KIOGui KCoreAddons KConfig KConfigCore KService KJobWidgets KWidgetsAddons KWindowSystem)
FLAGS := -std=c++20 -fPIC -Wall -Wextra $(QT_CFLAGS) $(addprefix -isystem,$(KDE_HEADERS)) -I$(BUILD)
LIBS := -lKF6KIOWidgets -lKF6KIOCore -lKF6CoreAddons $(QT_LIBS)
OVERLAY := onedrivefuseoverlay.so
ACTIONS := onedrivefuseactions.so
BALOO := onedrive-fuse-baloo
BINDIR ?= /usr/bin

.PHONY: all check check-mount install uninstall clean
all: $(BUILD)/$(OVERLAY) $(BUILD)/$(ACTIONS) $(BUILD)/$(BALOO)

$(BUILD)/$(BALOO): baloo.cpp | $(BUILD)
	$(CXX) $(CPPFLAGS) $(CXXFLAGS) $(FLAGS) $$(pkg-config --cflags Qt6DBus) $< $(LDFLAGS) -lKF6ConfigCore $$(pkg-config --libs Qt6DBus) -o $@

$(BUILD):
	mkdir -p $@

$(BUILD)/%.moc: %.cpp actions.json | $(BUILD)
	$(MOC) $(QT_CFLAGS) $(addprefix -I,$(KDE_HEADERS)) $< -o $@

$(BUILD)/client.o: client.cpp client.h | $(BUILD)
	$(CXX) $(CPPFLAGS) $(CXXFLAGS) $(FLAGS) -c $< -o $@

$(BUILD)/$(OVERLAY): overlay.cpp $(BUILD)/client.o $(BUILD)/overlay.moc overlay.h
	$(CXX) $(CPPFLAGS) $(CXXFLAGS) $(FLAGS) -shared $< $(BUILD)/client.o $(LDFLAGS) -Wl,-z,defs $(LIBS) -o $@

$(BUILD)/$(ACTIONS): actions.cpp $(BUILD)/client.o $(BUILD)/actions.moc
	$(CXX) $(CPPFLAGS) $(CXXFLAGS) $(FLAGS) -shared $< $(BUILD)/client.o $(LDFLAGS) -Wl,-z,defs $(LIBS) -o $@

$(BUILD)/test: test.cpp $(BUILD)/client.o overlay.h
	$(CXX) $(CPPFLAGS) $(CXXFLAGS) $(FLAGS) $< $(BUILD)/client.o $(LDFLAGS) $(LIBS) -o $@

check: all $(BUILD)/test
	QT_QPA_PLATFORM=offscreen $(BUILD)/test
	python3 test_baloo.py $(BUILD)/$(BALOO)

check-mount: all $(BUILD)/test
	python3 test_mount.py $(BUILD)/test

install: all
	install -Dm755 $(BUILD)/$(BALOO) "$(DESTDIR)$(BINDIR)/$(BALOO)"
	install -Dm755 $(BUILD)/$(OVERLAY) "$(DESTDIR)$(PLUGINS)/overlayicon/$(OVERLAY)"
	install -Dm755 $(BUILD)/$(ACTIONS) "$(DESTDIR)$(PLUGINS)/kfileitemaction/$(ACTIONS)"
	for f in ../nautilus/icons/onedrive-fuse-*.svg; do \
		install -Dm644 "$$f" "$(DESTDIR)$(ICONS)/onedrive-dolphin-$${f##*onedrive-fuse-}" || exit 1; \
	done

uninstall:
	rm -f "$(DESTDIR)$(BINDIR)/$(BALOO)"
	rm -f "$(DESTDIR)$(PLUGINS)/overlayicon/$(OVERLAY)" "$(DESTDIR)$(PLUGINS)/kfileitemaction/$(ACTIONS)"
	rm -f "$(DESTDIR)$(ICONS)"/onedrive-dolphin-*.svg

clean:
	rm -f $(addprefix $(BUILD)/,client.o overlay.moc actions.moc $(OVERLAY) $(ACTIONS) $(BALOO) test)
