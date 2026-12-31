import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

const APP_ID = 'io.github.ocdi.OneDriveFuse';
const GAP = 12;

export default class DownloadPlacement extends Extension {
    enable() {
        this._map = global.window_manager.connect('map', (_manager, actor) => {
            const win = actor.get_meta_window();
            if (!['Pilvora download', 'OneDrive download'].includes(win?.get_title()))
                return;

            // Standalone GTK windows can use the executable as their app ID.
            const app = win.get_gtk_application_id() ?? win.get_wm_class();
            if (app !== APP_ID && app !== 'onedrive-fuse-tray')
                return;

            const layout = Main.layoutManager;
            const area = layout.getWorkAreaForMonitor(layout.primaryIndex);
            const frame = win.get_frame_rect();
            const x = area.x + Math.max(0, area.width - frame.width - GAP);
            const y = area.y + Math.max(0, Math.min(GAP, area.height - frame.height));
            win.move_frame(false, x, y);
        });
    }

    disable() {
        global.window_manager.disconnect(this._map);
        this._map = null;
    }
}
