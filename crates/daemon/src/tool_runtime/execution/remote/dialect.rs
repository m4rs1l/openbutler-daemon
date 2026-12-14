use super::*;

/// The origin's declared dialect facts commands are generated
/// against.
#[derive(Debug, Clone)]
pub(super) struct Dialect {
    pub(super) shell: String,
    pub(super) platform: String,
}

impl Dialect {
    pub(super) fn from_handle(handle: &OriginHandle) -> Self {
        let mut dialect = Self {
            shell: handle.shell.clone(),
            platform: handle.platform.clone(),
        };
        if dialect.shell.is_empty() {
            dialect.shell = if dialect.platform.starts_with("windows") {
                "powershell".to_owned()
            } else {
                "posix".to_owned()
            };
        }
        dialect
    }

    pub(super) fn is_posix(&self) -> bool {
        self.shell == "posix"
    }
    pub(super) fn is_powershell(&self) -> bool {
        self.shell == "powershell"
    }
    pub(super) fn is_cmd(&self) -> bool {
        self.shell == "cmd"
    }
    pub(super) fn is_macos(&self) -> bool {
        self.platform.starts_with("macos")
    }

    /// One literal argument in this dialect.
    pub(super) fn q(&self, value: &str) -> String {
        if self.is_posix() {
            format!("'{}'", value.replace('\'', "'\\''"))
        } else if self.is_powershell() {
            format!("'{}'", value.replace('\'', "''"))
        } else {
            format!("\"{}\"", value.replace('"', "\\\""))
        }
    }

    /// Wraps a PowerShell fragment for the cmd fallback shell.
    pub(super) fn ps(&self, fragment: &str) -> String {
        if self.is_cmd() {
            format!("powershell -NoProfile -Command \"{fragment}\"")
        } else {
            fragment.to_owned()
        }
    }

    /// Probe: prints `dir`, `file <size>` or `missing`.
    pub(super) fn probe_cmd(&self, abs: &str) -> String {
        if self.is_cmd() {
            let trimmed = abs.trim_end_matches(['/', '\u{5c}']);
            return format!(
                "if exist \"{trimmed}\\\" (echo dir) else if exist \"{trimmed}\" (for %F in (\"{trimmed}\") do @echo file %~zF) else echo missing"
            );
        }
        if self.is_posix() {
            let q = self.q(abs);
            format!(
                "if [ -d {q} ]; then echo dir; elif [ -f {q} ]; then printf 'file %s\n' \"$(stat -c %s {q} 2>/dev/null || stat -f %z {q})\"; else echo missing; fi"
            )
        } else {
            let q = self.q(abs);
            self.ps(&format!(
                "$i=Get-Item -LiteralPath {q} -ErrorAction SilentlyContinue; if($null -eq $i){{'missing'}}elseif($i.PSIsContainer){{'dir'}}else{{\"file $($i.Length)\"}}"
            ))
        }
    }

    /// The file's bytes as base64 on stdout.
    /// The file's bytes as base64 on stdout.
    pub(super) fn read_b64_cmd(&self, abs: &str) -> String {
        if self.is_cmd() {
            return format!(
                "certutil -encode \"{abs}\" \"{abs}.ob-b64\" >nul && type \"{abs}.ob-b64\" && del \"{abs}.ob-b64\""
            );
        }
        if self.is_posix() {
            format!("base64 < {}", self.q(abs))
        } else {
            self.ps(&format!(
                "[Convert]::ToBase64String([IO.File]::ReadAllBytes({}))",
                self.q(abs)
            ))
        }
    }

    /// Directory entry names, one per line.
    /// Directory entry names, one per line.
    pub(super) fn list_names_cmd(&self, abs_dir: &str) -> String {
        if self.is_cmd() {
            return format!("dir /b /a {}", self.q(abs_dir));
        }
        if self.is_posix() {
            format!("ls -1A -- {}", self.q(abs_dir))
        } else {
            self.ps(&format!(
                "Get-ChildItem -LiteralPath {} -Force | ForEach-Object {{ $_.Name }}",
                self.q(abs_dir)
            ))
        }
    }

    /// Every file under the root, absolute paths one per line.
    pub(super) fn list_files_cmd(&self, abs_root: &str) -> String {
        if self.is_cmd() {
            return format!("dir /s /b /a-d {}", self.q(abs_root));
        }
        if self.is_posix() {
            format!("find {} -type f -print", self.q(abs_root))
        } else {
            self.ps(&format!(
                "Get-ChildItem -Recurse -File -Force -LiteralPath {} | ForEach-Object {{ $_.FullName }}",
                self.q(abs_root)
            ))
        }
    }

    /// Search hits as `path:line:text` lines.
    pub(super) fn search_cmd(
        &self,
        abs_root: &str,
        is_file: bool,
        pattern: &str,
        regex: bool,
    ) -> String {
        if self.is_cmd() {
            return if is_file {
                format!("findstr /n /c:\"{pattern}\" {}", self.q(abs_root))
            } else {
                format!(
                    "findstr /s /n /c:\"{pattern}\" {}",
                    self.q(&format!("{abs_root}\\*"))
                )
            };
        }
        if self.is_posix() {
            let flag = if regex { "-E" } else { "-F" };
            if is_file {
                format!(
                    "grep -n {flag} -e {} -- {}",
                    self.q(pattern),
                    self.q(abs_root)
                )
            } else {
                format!(
                    "grep -rn {flag} -e {} -- {}",
                    self.q(pattern),
                    self.q(abs_root)
                )
            }
        } else {
            let simple = if regex { "" } else { " -SimpleMatch" };
            if is_file {
                self.ps(&format!(
                    "Select-String{simple} -LiteralPath {} -Pattern {} | ForEach-Object {{ \"$($_.Path):$($_.LineNumber):$($_.Line)\" }}",
                    self.q(abs_root),
                    self.q(pattern)
                ))
            } else {
                self.ps(&format!(
                    "Get-ChildItem -Recurse -File -Force -LiteralPath {} | Select-String{simple} -Pattern {} | ForEach-Object {{ \"$($_.Path):$($_.LineNumber):$($_.Line)\" }}",
                    self.q(abs_root),
                    self.q(pattern)
                ))
            }
        }
    }

    /// Create the parent directory and truncate the temp file.
    pub(super) fn trunc_cmd(&self, abs_tmp: &str, abs_dir: &str) -> String {
        if self.is_cmd() {
            return format!(
                "if not exist \"{abs_dir}\" mkdir \"{abs_dir}\" && echo -----BEGIN CERTIFICATE-----> \"{abs_tmp}\""
            );
        }
        if self.is_posix() {
            format!("mkdir -p -- {} && : > {}", self.q(abs_dir), self.q(abs_tmp))
        } else {
            self.ps(&format!(
                "[IO.Directory]::CreateDirectory({}) | Out-Null; [IO.File]::WriteAllBytes({},[byte[]]@())",
                self.q(abs_dir),
                self.q(abs_tmp)
            ))
        }
    }

    /// Append one base64 chunk to the temp file.
    pub(super) fn append_cmd(&self, abs_tmp: &str, chunk_b64: &str) -> String {
        if self.is_cmd() {
            return format!("echo {chunk_b64} >> \"{abs_tmp}\"");
        }
        if self.is_posix() {
            let decoder = if self.is_macos() { "-D" } else { "-d" };
            format!(
                "printf %s {} | base64 {decoder} >> {}",
                self.q(chunk_b64),
                self.q(abs_tmp)
            )
        } else {
            self.ps(&format!(
                "[IO.File]::AppendAllBytes({},[Convert]::FromBase64String({}))",
                self.q(abs_tmp),
                self.q(chunk_b64)
            ))
        }
    }

    /// Decode the certutil envelope (cmd dialect write path).
    pub(super) fn decode_cmd(&self, abs_tmp: &str, abs_out: &str) -> String {
        format!("certutil -decode \"{abs_tmp}\" \"{abs_out}\" >nul")
    }

    pub(super) fn move_cmd(&self, abs_tmp: &str, abs_path: &str) -> String {
        if self.is_posix() {
            format!("mv -f {} {}", self.q(abs_tmp), self.q(abs_path))
        } else if self.is_cmd() {
            format!("move /Y \"{abs_tmp}\" \"{abs_path}\"")
        } else {
            self.ps(&format!(
                "Move-Item -Force -LiteralPath {} -Destination {}",
                self.q(abs_tmp),
                self.q(abs_path)
            ))
        }
    }
}
