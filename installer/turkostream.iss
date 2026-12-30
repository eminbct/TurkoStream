; TurkoStream kurulum betiği (Inno Setup 6). Derleme: tools\package-setup.ps1
#ifndef AppVersion
  #define AppVersion "0.2.1"
#endif
#ifndef StageDir
  #define StageDir "..\target\dist-stage"
#endif

[Setup]
AppId={{6B1D3C52-7A0E-4E5B-9C41-5A2F0C8D1E02}
AppName=TurkoStream
AppVersion={#AppVersion}
AppVerName=TurkoStream {#AppVersion}
AppPublisher=TurkoStream
DefaultDirName={localappdata}\Programs\TurkoStream
DefaultGroupName=TurkoStream
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\dist
OutputBaseFilename=TurkoStream-{#AppVersion}-Setup
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\TurkoStream.exe
Compression=lzma2/fast
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
CloseApplicationsFilter=*.exe,*.dll
RestartApplications=no

[Languages]
Name: "turkish"; MessagesFile: "compiler:Languages\Turkish.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

; 0.4.1 ve öncesinin Python + VapourSynth klasörü, artık kullanılmıyor.
[InstallDelete]
Type: filesandordirs; Name: "{app}\media\vapoursynth"

[Files]
Source: "{#StageDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\TurkoStream"; Filename: "{app}\TurkoStream.exe"
Name: "{autodesktop}\TurkoStream"; Filename: "{app}\TurkoStream.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\TurkoStream.exe"; Description: "{cm:LaunchProgram,TurkoStream}"; Flags: nowait postinstall skipifsilent
Filename: "{app}\TurkoStream.exe"; Flags: nowait skipifnotsilent
