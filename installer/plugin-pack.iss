; TurkoStream eklenti paketi: .cs3 dosyalari + temiz depo listesi. Derleme: tools\export-plugins-pack.ps1
#ifndef StageDir
  #define StageDir "..\target\plugin-pack-stage"
#endif

[Setup]
AppId={{9E4B7A31-52C8-4D0F-8B6A-3C1D7F20A5E9}
AppName=TurkoStream Eklenti Paketi
AppVersion=1.0
DefaultDirName={localappdata}\TurkoStream
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
PrivilegesRequired=lowest
Uninstallable=no
CreateUninstallRegKey=no
ArchitecturesAllowed=x64compatible
OutputDir=..\dist
OutputBaseFilename=TurkoStream-EklentiPaketi
Compression=lzma2/fast
SolidCompression=yes
WizardStyle=modern

[Languages]
Name: "turkish"; MessagesFile: "compiler:Languages\Turkish.isl"

[Files]
Source: "{#StageDir}\plugins\*.cs3"; DestDir: "{localappdata}\TurkoStream\plugins"; Flags: ignoreversion
Source: "{#StageDir}\install-repos.ps1"; DestDir: "{tmp}"; Flags: deleteafterinstall
Source: "{#StageDir}\merge-repos.exe"; DestDir: "{tmp}"; Flags: deleteafterinstall
Source: "{#StageDir}\vcruntime140.dll"; DestDir: "{tmp}"; Flags: deleteafterinstall
Source: "{#StageDir}\catalog.db"; DestDir: "{tmp}"; Flags: deleteafterinstall
Source: "{#StageDir}\repos.json"; DestDir: "{tmp}"; Flags: deleteafterinstall

[Run]
Filename: "powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File ""{tmp}\install-repos.ps1"" -Dest ""{localappdata}\TurkoStream"""; Flags: runhidden waituntilterminated
