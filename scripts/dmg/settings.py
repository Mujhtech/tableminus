# dmgbuild's layout for the TableMinus disk image window.
# Positions must match scripts/dmg/background.swift.
import os.path

app = defines["app"]  # noqa: F821 (dmgbuild provides it)
background_dir = defines["background_dir"]  # noqa: F821
app_name = os.path.basename(app)

format = "ULFO"  # LZFSE: small, and opens on every macOS TableMinus runs on
filesystem = "APFS"
files = [app]
symlinks = {"Applications": "/Applications"}
hide_extension = [app_name]
icon = os.path.join(app, "Contents", "Resources", "AppIcon.icns")

background = os.path.join(background_dir, "background.tiff")
window_rect = ((200, 120), (600, 390))
default_view = "icon-view"
show_status_bar = False
show_tab_view = False
show_toolbar = False
show_pathbar = False
show_sidebar = False
icon_size = 120
text_size = 13
label_pos = "bottom"
icon_locations = {
    app_name: (152, 144),
    "Applications": (448, 144),
}
