# A foreign window for the desktop control test. It writes where its
# controls are (0-1000, like the model's points) and what happened.
param([string]$Dir)
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -Namespace Pc -Name Dpi -MemberDefinition '[DllImport("user32.dll")] public static extern bool SetProcessDPIAware();'
[Pc.Dpi]::SetProcessDPIAware() | Out-Null
$form = New-Object System.Windows.Forms.Form
# In front of the app, which stays open during `computer.use`.
$form.TopMost = $true
$form.Text = 'Control target'; $form.StartPosition = 'Manual'
$form.Location = New-Object System.Drawing.Point(120, 90)
$form.ClientSize = New-Object System.Drawing.Size(560, 300)
$box = New-Object System.Windows.Forms.TextBox
$box.SetBounds(30, 30, 400, 30)
# Old text boxes have no Ctrl+A of their own.
$box.Add_KeyDown({ if ($_.Control -and $_.KeyCode -eq 'A') { $box.SelectAll(); $_.SuppressKeyPress = $true } })
$button = New-Object System.Windows.Forms.Button
$button.Text = 'Save'; $button.SetBounds(30, 90, 120, 40)
$list = New-Object System.Windows.Forms.ListBox
$list.SetBounds(200, 90, 230, 160)
1..200 | ForEach-Object { [void]$list.Items.Add("Row $_") }
$button.Add_Click({ [IO.File]::WriteAllText("$Dir\saved.txt", $box.Text + "|" + $list.TopIndex) })
# How long F8 was down.
$watch = New-Object System.Diagnostics.Stopwatch
$form.KeyPreview = $true
$form.Add_KeyDown({ if ($_.KeyCode -eq 'F8' -and -not $watch.IsRunning) { $watch.Restart() } })
$form.Add_KeyUp({ if ($_.KeyCode -eq 'F8') { $watch.Stop(); [IO.File]::WriteAllText("$Dir\held.txt", [string]$watch.ElapsedMilliseconds) } })
$form.Controls.AddRange(@($box, $button, $list))
$form.Add_Shown({
  $form.Activate()
  $s = [System.Windows.Forms.Screen]::FromControl($form).Bounds
  $out = @{}
  foreach ($c in @{ box = $box; button = $button; list = $list }.GetEnumerator()) {
    $p = $c.Value.PointToScreen((New-Object System.Drawing.Point([int]($c.Value.Width / 2), [int]($c.Value.Height / 2))))
    $out[$c.Key] = @{ x = ($p.X - $s.X + 0.5) * 1000 / $s.Width; y = ($p.Y - $s.Y + 0.5) * 1000 / $s.Height }
  }
  [IO.File]::WriteAllText("$Dir\points.json", ($out | ConvertTo-Json))
})
[System.Windows.Forms.Application]::Run($form)
