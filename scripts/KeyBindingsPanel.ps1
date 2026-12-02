param(
    [Parameter(Mandatory = $true)][string]$BindingsPath,
    [switch]$Validate,
    [string]$PreviewPath,
    [ValidateSet('F8','F9')][string]$ToggleKey = 'F8'
)

$ErrorActionPreference = 'Stop'
$file = [IO.Path]::GetFullPath($BindingsPath)
$panelTemp = Join-Path (Split-Path -Parent $file) 'cache\key-panel'
[void][IO.Directory]::CreateDirectory($panelTemp)
$env:TEMP = $panelTemp
$env:TMP = $panelTemp
Add-Type -AssemblyName PresentationCore, PresentationFramework, WindowsBase

$actions = [ordered]@{
    MoveUp = '前进 / 油门'
    MoveDown = '后退 / 刹车'
    MoveLeft = '向左走 / 左转'
    MoveRight = '向右走 / 右转'
    StickMode = '鼠标模拟右摇杆 · 按住'
    RT = '开火'
    LT = '瞄准 / 互动'
    A = '确认 / 跑步'
    B = '返回 / 放下'
    X = '跳跃 / 攀爬'
    Y = '互动 / 上下车'
    LB = '武器轮盘 / 收起武器'
    RB = '掩体'
    LS = '左摇杆按下'
    RS = '右摇杆按下'
    FocusMode = '专注模式'
    Menu = '暂停'
    View = '地图 / 视角'
    DpadUp = '十字键 · 上'
    DpadDown = '十字键 · 下'
    DpadLeft = '十字键 · 左'
    DpadRight = '十字键 · 右'
    PhonePreviousApp = '手机 · 上一个应用'
    PhoneNextApp = '手机 · 下一个应用'
    PhoneUp = '手机 · 应用内向上'
    PhoneDown = '手机 · 应用内向下'
    PhoneStickUp = '手机 · 右摇杆向上'
    PhoneStickDown = '手机 · 右摇杆向下'
    PhoneConfirm = '手机 · 辅助确认'
    PhoneBack = '手机 · 辅助返回'
}

$original = [IO.File]::ReadAllText($file)
if ($original -notmatch '(?im)^\s*FocusMode\s*=') { $actions.Remove('FocusMode') }
if ($original -notmatch '(?im)^\s*StickMode\s*=') { $actions.Remove('StickMode') }
if ($original -notmatch '(?im)^\s*PhonePreviousApp\s*=') {
    foreach ($name in @($actions.Keys | Where-Object { $_ -like 'Phone*' })) {
        $actions.Remove($name)
    }
}
$rows = @(foreach ($name in $actions.Keys) {
    $pattern = '(?im)^\s*' + [regex]::Escape($name) + '\s*=([^#\r\n]*)'
    $keys = @([regex]::Matches($original, $pattern) | ForEach-Object {
        $_.Groups[1].Value -split ',' | ForEach-Object { $_.Trim() } | Where-Object { $_ }
    })
    [pscustomobject]@{ Id=$name; Action=$actions[$name]; Keys=$keys; Main=''; Backup=''; Changed=$false }
})

$markup = @'
<Window xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
        xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
        Title="VIctory · 键鼠设置" Width="950" Height="630" MinWidth="800" MinHeight="500"
        WindowStartupLocation="CenterScreen" Topmost="True" ShowActivated="True"
        FontFamily="Microsoft YaHei UI" FontSize="14" Background="#12161E" Foreground="#E9EDF4">
  <Window.Resources>
    <SolidColorBrush x:Key="Card" Color="#1B212D"/>
    <SolidColorBrush x:Key="Muted" Color="#A9B5C8"/>
    <Style TargetType="Button">
      <Setter Property="Foreground" Value="#ECF2FA"/>
      <Setter Property="Background" Value="#2D3A50"/>
      <Setter Property="BorderThickness" Value="0"/>
      <Setter Property="Padding" Value="14,9"/>
      <Setter Property="Margin" Value="0,0,0,8"/>
      <Setter Property="Cursor" Value="Hand"/>
      <Setter Property="Template">
        <Setter.Value>
          <ControlTemplate TargetType="Button">
            <Border Background="{TemplateBinding Background}" CornerRadius="7" Padding="{TemplateBinding Padding}">
              <ContentPresenter HorizontalAlignment="Center" VerticalAlignment="Center"/>
            </Border>
            <ControlTemplate.Triggers>
              <Trigger Property="IsMouseOver" Value="True"><Setter Property="Opacity" Value="0.84"/></Trigger>
              <Trigger Property="IsEnabled" Value="False"><Setter Property="Opacity" Value="0.45"/></Trigger>
            </ControlTemplate.Triggers>
          </ControlTemplate>
        </Setter.Value>
      </Setter>
    </Style>
  </Window.Resources>
  <Grid Margin="28">
    <Grid.RowDefinitions>
      <RowDefinition Height="Auto"/><RowDefinition Height="*"/><RowDefinition Height="Auto"/><RowDefinition Height="Auto"/>
    </Grid.RowDefinitions>
    <DockPanel Margin="0,0,0,20" LastChildFill="True">
      <StackPanel DockPanel.Dock="Right" Orientation="Horizontal" VerticalAlignment="Center">
        <TextBlock Text="鼠标灵敏度" Foreground="{StaticResource Muted}" VerticalAlignment="Center" Margin="0,0,10,0"/>
        <TextBox x:Name="Sensitivity" Width="75" Padding="9,6" Background="#202A39" Foreground="#FFFFFF"
                 BorderBrush="#3C4B61" CaretBrush="White" Margin="0,0,22,0"/>
        <TextBlock Text="搜索" Foreground="{StaticResource Muted}" VerticalAlignment="Center" Margin="0,0,10,0"/>
        <TextBox x:Name="Search" Width="200" Padding="9,6" Background="#202A39" Foreground="#FFFFFF"
                 BorderBrush="#3C4B61" CaretBrush="White" ToolTip="搜索动作或按键"/>
      </StackPanel>
      <TextBlock Text="键鼠设置" FontSize="26" FontWeight="Bold"/>
    </DockPanel>
    <Grid Grid.Row="1">
      <Grid.ColumnDefinitions><ColumnDefinition Width="*"/><ColumnDefinition Width="18"/><ColumnDefinition Width="276"/></Grid.ColumnDefinitions>
      <Border CornerRadius="9" Background="{StaticResource Card}" Padding="12">
        <ListView x:Name="Actions" BorderThickness="0" Background="Transparent" Foreground="#E9EDF4" SelectionMode="Single">
          <ListView.Resources>
            <Style TargetType="GridViewColumnHeader">
              <Setter Property="Background" Value="#28364B"/><Setter Property="Foreground" Value="#D8E3F4"/>
              <Setter Property="HorizontalContentAlignment" Value="Left"/><Setter Property="Padding" Value="8"/>
            </Style>
            <Style TargetType="ListViewItem">
              <Setter Property="MinHeight" Value="35"/>
              <Setter Property="Template">
                <Setter.Value>
                  <ControlTemplate TargetType="ListViewItem">
                    <Border x:Name="Row" Background="Transparent" CornerRadius="4" Padding="2,7">
                      <GridViewRowPresenter Content="{TemplateBinding Content}" VerticalAlignment="Center"
                        Columns="{Binding View.Columns, RelativeSource={RelativeSource AncestorType=ListView}}"/>
                    </Border>
                    <ControlTemplate.Triggers>
                      <Trigger Property="IsMouseOver" Value="True"><Setter TargetName="Row" Property="Background" Value="#28364B"/></Trigger>
                      <Trigger Property="IsSelected" Value="True"><Setter TargetName="Row" Property="Background" Value="#215C62"/></Trigger>
                    </ControlTemplate.Triggers>
                  </ControlTemplate>
                </Setter.Value>
              </Setter>
            </Style>
          </ListView.Resources>
          <ListView.View><GridView>
            <GridViewColumn Header="动作" Width="186" DisplayMemberBinding="{Binding Action}"/>
            <GridViewColumn Header="主键" Width="120" DisplayMemberBinding="{Binding Main}"/>
            <GridViewColumn Header="备用键" Width="220" DisplayMemberBinding="{Binding Backup}"/>
          </GridView></ListView.View>
        </ListView>
      </Border>
      <Border Grid.Column="2" CornerRadius="9" Background="{StaticResource Card}" Padding="17">
        <Grid>
          <Grid.RowDefinitions>
            <RowDefinition Height="Auto"/><RowDefinition Height="*"/><RowDefinition Height="Auto"/>
          </Grid.RowDefinitions>
          <TextBlock x:Name="SelectedAction" FontSize="17" FontWeight="SemiBold" Margin="0,0,0,10"/>
          <ListBox x:Name="Aliases" Grid.Row="1" Background="#202A39" Foreground="#F5F8FF"
                   BorderThickness="0" Padding="5" Margin="0,0,0,13" MinHeight="90"/>
          <StackPanel Grid.Row="2">
            <Button x:Name="RecordMain" Content="录入主键"/>
            <Button x:Name="AddAlternate" Content="添加备用键"/>
            <Button x:Name="ReplaceAlias" Content="替换所选键"/>
            <Button x:Name="RemoveAlias" Content="删除所选键"/>
          </StackPanel>
        </Grid>
      </Border>
    </Grid>
    <Expander x:Name="ControlsHelp" Grid.Row="2" Header="操作说明" Foreground="#E9EDF4" Margin="0,14,0,0">
      <StackPanel Background="{StaticResource Card}" Margin="0,8,0,0">
        <TextBlock x:Name="DrivingHelp" Foreground="#E9EDF4" TextWrapping="Wrap" Padding="12,8,12,4"/>
        <TextBlock x:Name="BumperHelp" Foreground="#E9EDF4" TextWrapping="Wrap" Padding="12,4,12,4"/>
        <TextBlock Foreground="#E9EDF4" TextWrapping="Wrap" Padding="12,4,12,4"
                   Text="船只和自行车：L3 对应 E。"/>
        <TextBlock Foreground="#E9EDF4" TextWrapping="Wrap" Padding="12,4,12,8"
                   Text="地图：直接滚轮缩放。按住 Alt 再滚动可浏览左侧列表。"/>
      </StackPanel>
    </Expander>
    <DockPanel Grid.Row="3" Margin="0,12,0,0">
      <StackPanel DockPanel.Dock="Right" Orientation="Horizontal">
        <Button x:Name="Cancel" Content="取消" Margin="0,0,10,0" MinWidth="70"/>
        <Button x:Name="Apply" Content="保存并返回游戏" Margin="0" Background="#166C67"/>
      </StackPanel>
      <TextBlock x:Name="Status" Foreground="{StaticResource Muted}" VerticalAlignment="Center"
                 Text="可以录入鼠标侧键。组合键请按住各键后再全部松开。" TextWrapping="Wrap" Margin="0,0,18,0"/>
    </DockPanel>
  </Grid>
</Window>
'@

$xml = [xml]$markup
$reader = New-Object System.Xml.XmlNodeReader $xml
$window = [Windows.Markup.XamlReader]::Load($reader)
$reader.Close()
$list = $window.FindName('Actions')
$aliasList = $window.FindName('Aliases')
$selectedAction = $window.FindName('SelectedAction')
$status = $window.FindName('Status')
$query = $window.FindName('Search')
$apply = $window.FindName('Apply')
$replace = $window.FindName('ReplaceAlias')
$remove = $window.FindName('RemoveAlias')
$primary = $window.FindName('RecordMain')
$backup = $window.FindName('AddAlternate')
$sensitivity = $window.FindName('Sensitivity')
$controlsHelp = $window.FindName('ControlsHelp')
$drivingHelp = $window.FindName('DrivingHelp')
$bumperHelp = $window.FindName('BumperHelp')
$showControlsHelp = $Validate -or $env:VICTORY_KEY_PANEL_DRIVING_HELP -eq '1'
$controlsHelp.Visibility = if ($showControlsHelp) { 'Visible' } else { 'Collapsed' }
$sensitivity.Text = if ($original -match '(?im)^\s*Sensitivity\s*=\s*([^#\r\n]+)') { $Matches[1].Trim() } else { '0.045' }
$sensitivity.Tag = $sensitivity.Text

$capture = $null
$down = New-Object 'System.Collections.Generic.HashSet[int]'
$recorded = New-Object 'System.Collections.Generic.HashSet[int]'
$names = @{
    1='Mouse1'; 2='Mouse2'; 4='Mouse3'; 5='Mouse4'; 6='Mouse5'
    8='Backspace'; 9='Tab'; 13='Enter'; 14='WheelUp'; 15='WheelDown'; 16='Shift'; 17='Ctrl'; 18='Alt'; 32='Space'
    37='Left'; 38='Up'; 39='Right'; 40='Down'
}
$display = @{
    Mouse1='鼠标左键'; Mouse2='鼠标右键'; Mouse3='鼠标中键'; Mouse4='侧键 1'; Mouse5='侧键 2'
    WheelUp='滚轮向上'; WheelDown='滚轮向下'
    Up='↑'; Down='↓'; Left='←'; Right='→'; Space='空格'; Esc='Esc'
}

function Format-Chord([string]$chord) {
    ($chord -split '\+' | ForEach-Object {
        $part = $_.Trim()
        if ($display.ContainsKey($part)) { $display[$part] } else { $part }
    }) -join ' + '
}

function Update-Row($row) {
    $row.Main = if ($row.Keys.Count) { Format-Chord $row.Keys[0] } else { '未绑定' }
    $row.Backup = (@($row.Keys | Select-Object -Skip 1) | ForEach-Object { Format-Chord $_ }) -join '、'
}

function Update-Aliases([int]$index = 0) {
    $row = $list.SelectedItem
    $selectedAction.Text = if ($row) { $row.Action } else { '选择动作' }
    $aliasList.ItemsSource = @(if ($row) { $row.Keys | ForEach-Object { Format-Chord $_ } })
    if ($aliasList.Items.Count) { $aliasList.SelectedIndex = [Math]::Min([Math]::Max($index,0), $aliasList.Items.Count-1) }
    $primary.IsEnabled = $null -ne $row
    $backup.IsEnabled = $null -ne $row
    $replace.IsEnabled = $aliasList.Items.Count -gt 0
    $remove.IsEnabled = $aliasList.Items.Count -gt 0
}

function Update-List {
    $keep = $list.SelectedItem
    $filter = $query.Text.Trim()
    foreach ($row in $rows) { Update-Row $row }
    if ($showControlsHelp) {
        $triggerKeys = ($rows | Where-Object Id -eq 'RT').Keys
        $bumper = if ($triggerKeys.Count) { ($triggerKeys | ForEach-Object { Format-Chord $_ }) -join '、' } else { '未绑定' }
        $drivingHelp.Text = "普通开汽车时，A 对应空格，X 对应 H，RB 对应 $bumper（沿用「开火」绑定）。"
        $cover = $rows | Where-Object Id -eq 'RB'
        $combos = @(if ($cover.Keys.Count) {
            foreach ($modifier in $rows | Where-Object { $_.Id -in 'LB','DpadLeft' -and $_.Keys.Count }) {
                "$($modifier.Main) + $($cover.Main)"
            }
        })
        $bumperHelp.Visibility = if ($combos.Count) { 'Visible' } else { 'Collapsed' }
        $bumperHelp.Text = "驾驶中的 RB 组合键：$($combos -join ' 或 ')。"
    }
    $list.ItemsSource = @($rows | Where-Object {
        !$filter -or $_.Action.IndexOf($filter,[StringComparison]::OrdinalIgnoreCase) -ge 0 -or
        ($_.Keys -join ' ').IndexOf($filter,[StringComparison]::OrdinalIgnoreCase) -ge 0
    })
    if ($keep -and $list.Items.Contains($keep)) { $list.SelectedItem = $keep }
    elseif ($list.Items.Count) { $list.SelectedIndex = 0 }
    Update-Aliases
}

function Start-Capture([int]$index) {
    if (!$list.SelectedItem) { return }
    $script:capture = @{ Row=$list.SelectedItem; Index=$index }
    $down.Clear()
    $recorded.Clear()
    $apply.IsEnabled = $false
    $status.Text = '正在录入：请按键或鼠标按钮。按住多个键可以组成组合键，全部松开后完成。Esc 取消。'
}

function Clear-Capture {
    $script:capture = $null
    $down.Clear()
    $recorded.Clear()
    $apply.IsEnabled = $true
}

function Convert-Key([int]$vk) {
    if ($vk -ge 0xA0 -and $vk -le 0xA5) { return 16 + [int][Math]::Floor(($vk-0xA0)/2) }
    $vk
}

function Name-Key([int]$vk) {
    if ($names.ContainsKey($vk)) { return $names[$vk] }
    if (($vk -ge 48 -and $vk -le 57) -or ($vk -ge 65 -and $vk -le 90)) { return [string][char]$vk }
    '0x{0:X2}' -f $vk
}

function Finish-Capture {
    $row = $capture.Row
    $index = $capture.Index
    $order = @{Expression={if ($_ -ge 16 -and $_ -le 18) {0} else {1}}}, @{Expression={$_}}
    $chord = (($recorded | Sort-Object -Property $order | ForEach-Object { Name-Key $_ }) -join '+')
    Clear-Capture
    if (!$chord) { return }
    $keys = @($row.Keys)
    $duplicate = [Array]::IndexOf($keys, $chord)
    if ($duplicate -ge 0 -and $duplicate -ne $index) {
        if ($index -ge 0 -and $index -lt $keys.Count) {
            $keys[$duplicate] = $keys[$index]
            $keys[$index] = $chord
        } else { $index = $duplicate }
    } elseif ($index -ge 0 -and $index -lt $keys.Count) {
        $keys[$index] = $chord
    } else {
        $index = $keys.Count
        $keys += $chord
    }
    $row.Keys = $keys
    $row.Changed = $true
    Update-List
    Update-Aliases $index
    $other = $rows | Where-Object { $_ -ne $row -and $_.Keys -contains $chord } | Select-Object -First 1
    $status.Text = if ($other) {"已录入 $chord，动作「$($other.Action)」也使用此键。"} else {"已录入：$(Format-Chord $chord)"}
}

function Capture-Press([int]$vk) {
    if ($vk -lt 1 -or $vk -gt 254) { return }
    $keyCode = Convert-Key $vk
    [void]$down.Add($keyCode)
    [void]$recorded.Add($keyCode)
}

function Capture-Release([int]$vk) {
    [void]$down.Remove((Convert-Key $vk))
    if ($down.Count -eq 0 -and $recorded.Count -gt 0) { Finish-Capture }
}

function Mouse-Vk($changed) {
    switch ([string]$changed) {
        Left { 1 }; Right { 2 }; Middle { 4 }; XButton1 { 5 }; XButton2 { 6 }; default { 0 }
    }
}

function Save-Bindings {
    $actual = [IO.File]::ReadAllText($file)
    $nl = if ($actual.Contains("`r`n")) { "`r`n" } else { "`n" }
    $seen = @{}
    $updates = @{}
    foreach ($row in $rows | Where-Object Changed) { $updates[$row.Id] = $row.Keys -join ', ' }
    if ($sensitivity.Text.Trim() -ne $sensitivity.Tag) {
        $value = [single]0
        $culture = [Globalization.CultureInfo]::InvariantCulture
        if (![single]::TryParse($sensitivity.Text, [Globalization.NumberStyles]::Float, $culture, [ref]$value) -or
            [single]::IsNaN($value) -or [single]::IsInfinity($value) -or $value -le 0) {
            $status.Text = '鼠标灵敏度需为大于 0 的数字，例如 0.8。'
            return $false
        }
        $updates['Sensitivity'] = $value.ToString($culture)
    }
    if (!$updates.Count) { return $true }
    $lines = @(foreach ($line in $actual.TrimEnd("`r","`n") -split '\r?\n') {
        if ($line -match '^\s*([A-Za-z]+)\s*=' -and $updates.ContainsKey($Matches[1])) {
            $action = $Matches[1]
            if (!$seen.ContainsKey($action)) { "$action = $($updates[$action])"; $seen[$action] = $true }
        } else { $line }
    })
    foreach ($action in $updates.Keys) {
        if (!$seen.ContainsKey($action)) { $lines += "$action = $($updates[$action])" }
    }
    $staged = $file + '.' + [Guid]::NewGuid().ToString('N') + '.tmp'
    $previous = $staged + '.bak'
    try {
        [IO.File]::WriteAllText($staged, ($lines -join $nl) + $nl, (New-Object Text.UTF8Encoding $false))
        [IO.File]::Replace($staged, $file, $previous)
    } catch {
        if (![IO.File]::Exists($file) -and [IO.File]::Exists($previous)) {
            [IO.File]::Move($previous, $file)
        }
        throw
    } finally {
        if ([IO.File]::Exists($staged)) { [IO.File]::Delete($staged) }
        if ([IO.File]::Exists($file) -and [IO.File]::Exists($previous)) { [IO.File]::Delete($previous) }
    }
    return $true
}

$list.Add_SelectionChanged({ Update-Aliases })
$query.Add_TextChanged({ Update-List })
$primary.Add_Click({ Start-Capture 0 })
$backup.Add_Click({ Start-Capture -1 })
$replace.Add_Click({ Start-Capture $aliasList.SelectedIndex })
$remove.Add_Click({
    $row = $list.SelectedItem
    $index = $aliasList.SelectedIndex
    if (!$row -or $index -lt 0) { return }
    $row.Keys = @(for ($i=0; $i -lt $row.Keys.Count; $i++) { if ($i -ne $index) { $row.Keys[$i] } })
    $row.Changed = $true
    Update-List
    Update-Aliases $index
    $status.Text = '已删除所选键。保存后生效。'
})
$window.Add_PreviewKeyDown({
    param($sender,$e)
    $code = if ($e.Key -eq 'System') { $e.SystemKey } else { $e.Key }
    if ($code -eq 'Escape' -or $code -eq $ToggleKey) {
        $e.Handled = $true
        if ($code -eq $ToggleKey -and $e.IsRepeat) { return }
        if ($script:capture) { Clear-Capture; $status.Text = '已取消录入。' }
        else { $window.Close() }
    } elseif ($script:capture) {
        $e.Handled = $true
        if ($code -ne 'F1') { Capture-Press ([Windows.Input.KeyInterop]::VirtualKeyFromKey($code)) }
    }
})
$window.Add_PreviewKeyUp({
    param($sender,$e)
    if ($script:capture) {
        $e.Handled = $true
        $code = if ($e.Key -eq 'System') { $e.SystemKey } else { $e.Key }
        Capture-Release ([Windows.Input.KeyInterop]::VirtualKeyFromKey($code))
    }
})
$window.Add_PreviewMouseDown({
    param($sender,$e)
    if ($script:capture) { $e.Handled = $true; Capture-Press (Mouse-Vk $e.ChangedButton) }
})
$window.Add_PreviewMouseUp({
    param($sender,$e)
    if ($script:capture) { $e.Handled = $true; Capture-Release (Mouse-Vk $e.ChangedButton) }
})
$window.Add_PreviewMouseWheel({
    param($sender,$e)
    if (!$script:capture) { return }
    $e.Handled = $true
    if ($script:capture.Row.Id -notlike 'Phone*') {
        $status.Text = '滚轮录入适用于手机动作。请选择其他按键。'
        return
    }
    $code = if ($e.Delta -gt 0) { 14 } else { 15 }
    Capture-Press $code
    Capture-Release $code
})
$window.Add_Deactivated({ if ($script:capture) { Clear-Capture; $status.Text = '已取消录入。' } })
$window.FindName('Cancel').Add_Click({ $window.Close() })
$apply.Add_Click({
    try { if (Save-Bindings) { $window.Close() } }
    catch { $status.Text = '保存失败。请检查键位配置文件是否可写。' }
})

Update-List
if ($Validate) {
    if ($list.Items.Count -ne $actions.Count -or !$list.SelectedItem) { throw 'The key bindings UI could not load its rows.' }
    $triggerRow = $rows | Where-Object Id -eq 'RT'
    $originalTriggerKeys = $triggerRow.Keys
    $triggerRow.Keys = @('Mouse1', 'Ctrl+Mouse4')
    Update-List
    if (!$drivingHelp.Text.Contains('RB 对应 鼠标左键、Ctrl + 侧键 1')) { throw 'Driving help did not display trigger aliases.' }
    $triggerRow.Keys = $originalTriggerKeys
    Update-List
    if ($rows | Where-Object Id -Match '^RightStick(?:Up|Down|Left|Right)$') { throw 'The panel exposes ignored legacy stick bindings.' }
    Start-Capture 0
    Capture-Press 0xA2
    Capture-Press 5
    Capture-Release 5
    Capture-Release 0xA2
    if ($rows[0].Keys[0] -ne 'Ctrl+Mouse4') { throw 'Combo capture failed.' }
    if ((Format-Chord 'Ctrl+Mouse4') -ne 'Ctrl + 侧键 1') { throw 'Combo display failed.' }
    $phoneRow = $rows | Where-Object Id -eq 'PhonePreviousApp'
    if ($phoneRow) {
        $list.SelectedItem = $phoneRow
        Start-Capture 0
        $wheel = [Windows.Input.MouseWheelEventArgs]::new([Windows.Input.Mouse]::PrimaryDevice, 0, -120)
        $wheel.RoutedEvent = [Windows.Input.Mouse]::PreviewMouseWheelEvent
        $window.RaiseEvent($wheel)
        if ($phoneRow.Keys[0] -ne 'WheelDown') { throw 'Phone wheel capture failed.' }
        $list.SelectedIndex = 0
    }
    $copy = $file + '.qa-' + [Guid]::NewGuid().ToString('N')
    try {
        [IO.File]::Copy($file, $copy)
        $file = $copy
        $sensitivity.Text = '0.75'
        if (!(Save-Bindings)) { throw 'Settings save failed.' }
        if ([IO.File]::ReadAllText($file) -notmatch '(?m)^MoveUp = Ctrl\+Mouse4') { throw 'Combo save failed.' }
        if ([IO.File]::ReadAllText($file) -notmatch '(?m)^Sensitivity = 0\.75\s*$') { throw 'Sensitivity save failed.' }
        if ($phoneRow -and [IO.File]::ReadAllText($file) -notmatch '(?m)^PhonePreviousApp = WheelDown\s*$') {
            throw 'Phone wheel save failed.'
        }
    } finally {
        if ([IO.File]::Exists($copy)) { [IO.File]::Delete($copy) }
    }
    if ($PreviewPath) {
        $controlsHelp.IsExpanded = $true
        $area = New-Object Windows.Size 950,630
        $surface = $window.Content
        $surface.Measure($area)
        $surface.Arrange((New-Object Windows.Rect $area))
        $surface.UpdateLayout()
        $image = New-Object Windows.Media.Imaging.RenderTargetBitmap 950,630,96,96,([Windows.Media.PixelFormats]::Pbgra32)
        $image.Render($surface)
        $png = New-Object Windows.Media.Imaging.PngBitmapEncoder
        $png.Frames.Add([Windows.Media.Imaging.BitmapFrame]::Create($image))
        $stream = [IO.File]::Create([IO.Path]::GetFullPath($PreviewPath))
        try { $png.Save($stream) } finally { $stream.Dispose() }
    }
    $window.Close()
    Write-Output 'Panel, chord capture, and binding save verified.'
    return
}
[void]$window.ShowDialog()
