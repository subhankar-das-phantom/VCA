; Optional Inno Setup 6 script for VCA (when ISCC.exe is installed).
; Standard installation on machines without Inno Setup uses native Rust `vca_setup.exe`.

[Setup]
AppId={{8D6B846B-4C7A-4F66-92A1-64D9D9E4A001}
AppName=VCA — Voice Controlled Actions
AppVersion=0.1.0
AppPublisher=VCA Project
DefaultDirName={localappdata}\Programs\VCA
DefaultGroupName=VCA
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputBaseFilename=VCA-0.1.0-InnoSetup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern

[Files]
Source: "..\target\release\vca.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\config\default.toml"; DestDir: "{app}\config"; Flags: ignoreversion
Source: "..\config\applications.example.toml"; DestDir: "{app}\config"; Flags: ignoreversion
Source: "..\extension\*"; DestDir: "{app}\extension"; Flags: ignoreversion recursesubdirs
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\docs\LICENSES.md"; DestDir: "{app}\docs"; Flags: ignoreversion

[Dirs]
Name: "{userappdata}\VCA"
Name: "{localappdata}\VCA\logs"

[Icons]
Name: "{group}\VCA"; Filename: "{app}\vca.exe"; Parameters: "gui"
Name: "{group}\Uninstall VCA"; Filename: "{uninstallexe}"

[Tasks]
Name: "startup"; Description: "Launch VCA minimized in the system tray when Windows starts"; Flags: unchecked

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "VCA"; ValueData: """{app}\vca.exe"" gui --minimized"; Flags: uninsdeletevalue; Tasks: startup

[Run]
Filename: "{app}\vca.exe"; Parameters: "install-nm-host --exe-path ""{app}\vca.exe"""; Flags: runhidden; Description: "Register local Chrome Native Messaging host manifest"
