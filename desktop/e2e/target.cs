// A foreign program for the desktop control test. It writes where its
// controls are (0-1000, like the model's points) and what arrived. It is
// compiled, because the app never controls PowerShell itself:
//   Add-Type -Path target.cs -OutputAssembly target.exe -OutputType WindowsApplication
//     -ReferencedAssemblies System.Windows.Forms, System.Drawing
using System;
using System.Diagnostics;
using System.Drawing;
using System.Globalization;
using System.IO;
using System.Runtime.InteropServices;
using System.Windows.Forms;

static class Target {
  [DllImport("user32.dll")] static extern bool SetProcessDPIAware();

  static string Point(Control c, Rectangle s) {
    var p = c.PointToScreen(new Point(c.Width / 2, c.Height / 2));
    return string.Format(CultureInfo.InvariantCulture, "{{\"x\":{0:F3},\"y\":{1:F3} }}",
      (p.X - s.X + 0.5) * 1000 / s.Width, (p.Y - s.Y + 0.5) * 1000 / s.Height);
  }

  [STAThread]
  static void Main(string[] args) {
    var dir = args[0];
    SetProcessDPIAware();
    var form = new Form {
      Text = "Control target", TopMost = true, KeyPreview = true, StartPosition = FormStartPosition.Manual,
      Location = new Point(120, 90), ClientSize = new Size(560, 300),
    };
    var box = new TextBox();
    box.SetBounds(30, 30, 400, 30);
    // Old text boxes have no Ctrl+A of their own.
    box.KeyDown += (o, e) => { if (e.Control && e.KeyCode == Keys.A) { box.SelectAll(); e.SuppressKeyPress = true; } };
    var button = new Button { Text = "Save" };
    button.SetBounds(30, 90, 120, 40);
    var send = new Button { Text = "Send" };
    send.SetBounds(30, 150, 120, 40);
    var list = new ListBox();
    list.SetBounds(200, 90, 230, 160);
    for (var i = 1; i <= 200; i++) list.Items.Add("Row " + i);
    button.Click += (o, e) => File.WriteAllText(Path.Combine(dir, "saved.txt"), box.Text + "|" + list.TopIndex);
    send.Click += (o, e) => File.WriteAllText(Path.Combine(dir, "sent.txt"), box.Text);
    // How long F8 was down.
    var watch = new Stopwatch();
    form.KeyDown += (o, e) => { if (e.KeyCode == Keys.F8 && !watch.IsRunning) watch.Restart(); };
    form.KeyUp += (o, e) => {
      if (e.KeyCode != Keys.F8) return;
      watch.Stop();
      File.WriteAllText(Path.Combine(dir, "held.txt"), watch.ElapsedMilliseconds.ToString());
    };
    form.Controls.AddRange(new Control[] { box, button, send, list });
    form.Shown += (o, e) => {
      form.Activate();
      var s = Screen.FromControl(form).Bounds;
      File.WriteAllText(Path.Combine(dir, "points.json"), "{\"box\":" + Point(box, s) + ",\"button\":" + Point(button, s)
        + ",\"send\":" + Point(send, s) + ",\"list\":" + Point(list, s)
        + ",\"screen\":{\"w\":" + s.Width + ",\"h\":" + s.Height + "}}");
    };
    Application.Run(form);
  }
}
