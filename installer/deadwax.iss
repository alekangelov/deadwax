; Run through release.ps1, which passes Version and Files.
[Setup]
AppId={{6D1B0E5C-2C0B-4E0E-9B7E-DEAD0A8A17E5}
AppName=Deadwax
AppVersion={#Version}
AppVerName=Deadwax {#Version}
AppPublisher=Deadwax
AppPublisherURL=https://github.com/alekangelov/deadwax
AppSupportURL=https://github.com/alekangelov/deadwax/issues
VersionInfoVersion={#Version}
DefaultDirName={autopf}\Deadwax
DisableProgramGroupPage=yes
DisableDirPage=auto
; For the one who installs it, without asking for an administrator.
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
OutputDir=..\dist
OutputBaseFilename=Deadwax-{#Version}-setup
SetupIconFile=..\ui\deadwax.ico
UninstallDisplayIcon={app}\deadwax.exe
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes

[Tasks]
Name: desktopicon; Description: "Put a shortcut on the desktop"

[Files]
Source: "{#Files}\*"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Deadwax"; Filename: "{app}\deadwax.exe"
Name: "{autodesktop}\Deadwax"; Filename: "{app}\deadwax.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\deadwax.exe"; Description: "Start Deadwax"; Flags: nowait postinstall skipifsilent
; After an update from within Deadwax, if it was asked to come back.
Filename: "{app}\deadwax.exe"; Flags: nowait; Check: Back('quiet')
Filename: "{app}\deadwax.exe"; Parameters: "--playing"; Flags: nowait; Check: Back('playing')

[Code]
function Back(how: String): Boolean;
begin
  Result := ExpandConstant('{param:relaunch|no}') = how;
end;
