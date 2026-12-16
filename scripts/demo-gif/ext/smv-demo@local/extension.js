// Recording helper for the demo GIF. It draws nothing of its own. It
// - exports org.smv.Demo on the session bus: Windows() lists the windows
//   with their frame rectangles, Move(title, x, y) moves one;
// - keeps the screen sharing and recording indicators hidden: the
//   ScreenCast and RemoteDesktop sessions that record the demo would
//   otherwise show them in the top bar.
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

const IFACE = `<node><interface name="org.smv.Demo">
  <method name="Windows"><arg type="s" direction="out"/></method>
  <method name="Move"><arg type="s" direction="in"/><arg type="i" direction="in"/>
    <arg type="i" direction="in"/><arg type="b" direction="out"/></method>
</interface></node>`;

class Service {
    Windows() {
        return JSON.stringify(global.get_window_actors().map(a => {
            const w = a.meta_window;
            const r = w.get_frame_rect();
            return {title: w.get_title() ?? '', x: r.x, y: r.y, w: r.width, h: r.height,
                type: w.get_window_type(), focus: w.has_focus(), wmclass: w.get_wm_class() ?? ""};
        }));
    }

    Move(title, x, y) {
        for (const a of global.get_window_actors()) {
            const w = a.meta_window;
            if (w.get_title() === title) {
                w.move_frame(true, x, y);
                return true;
            }
        }
        return false;
    }
}

export default class SmvDemo extends Extension {
    enable() {
        this._impl = Gio.DBusExportedObject.wrapJSObject(IFACE, new Service());
        this._impl.export(Gio.DBus.session, '/org/smv/Demo');
        this._name = Gio.bus_own_name_on_connection(Gio.DBus.session, 'org.smv.Demo',
            Gio.BusNameOwnerFlags.NONE, null, null);
        this._hide();
        this._timer = GLib.timeout_add(GLib.PRIORITY_HIGH, 50, () => {
            this._hide();
            return GLib.SOURCE_CONTINUE;
        });
    }

    _hide() {
        const sa = Main.panel.statusArea;
        for (const name of ['screenSharing', 'screenRecording']) {
            const ind = sa[name];
            if (ind && !ind._smvHidden) {
                ind.show = () => {};
                ind._smvHidden = true;
            }
            if (ind)
                ind.visible = false;
        }
        const ra = sa.quickSettings?._remoteAccess;
        if (ra?._indicator) {
            if (!ra._smvHidden) {
                ra._sync = () => (ra._indicator.visible = false);
                ra._smvHidden = true;
            }
            ra._indicator.visible = false;
        }
    }

    disable() {
        GLib.source_remove(this._timer);
        Gio.bus_unown_name(this._name);
        this._impl.unexport();
    }
}
