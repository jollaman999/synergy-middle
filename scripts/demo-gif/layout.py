# Screen points the scene uses, for a 1024x976 screen. Points inside a
# window are offsets from its frame's top left corner (the frame includes
# the title bar). Recalibrate with "desk.py shot" when the screen size or
# the settings window layout changes. The English and the Korean take
# (DEMO_LANG) put every one of these in the same place.
L = {
    "park": (950, 520),
    "park_info": (960, 640),
    "tray": (930, 16),
    "menu_settings": (860, 118),
    "menu_info": (852, 154),
    # GNOME's Remote Desktop dialog: "Allow Remote Interaction", "Share"
    "dlg_input": (575, 157),
    "dlg_share": (616, 23),
    # settings window: a point on the title bar, and one inside the window
    # away from any widget
    "title": (150, 18),
    "inside": (455, 54),
    "mode_combo": (255, 311),
    "mode_fixed": (195, 367),
    # Save and Close in fixed mode: polling_rate in place of min/max
    "save": (31, 499),
    "close": (88, 499),
    # a point in the text editor's text
    "editor_text": (160, 120),
    # where Writer's frame goes (below the settings window's title bar), and
    # a point on its page
    "writer_at": (155, 170),
    "writer_text": (130, 300),
}
