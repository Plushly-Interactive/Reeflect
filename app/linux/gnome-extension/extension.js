// Answers one DBus question for the Reeflect app: the process id of the window in front.
import Gio from 'gi://Gio';
import { Extension } from 'resource:///org/gnome/shell/extensions/extension.js';

const IFACE = `<node><interface name="app.reeflect.Focus"><method name="Pid"><arg type="i" direction="out"/></method></interface></node>`;

export default class ReeflectFocus extends Extension {
  enable() {
    this._object = Gio.DBusExportedObject.wrapJSObject(IFACE, {
      Pid: () => global.display.focus_window?.get_pid() ?? 0,
    });
    this._object.export(Gio.DBus.session, '/app/reeflect/Focus');
  }

  disable() {
    this._object.unexport();
    this._object = null;
  }
}
