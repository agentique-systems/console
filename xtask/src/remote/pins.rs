//! Every tool a builder image downloads, pinned by version and SHA-256.
//!
//! Sources of the hashes: the SHA-256 digests GitHub records for release assets (nextest,
//! cargo-deny, sccache, PowerShell, Git for Windows, Neovim, WSL), the SHA-256 python.org
//! publishes for each release file (its downloads API), the `.sha256` files rustup publishes,
//! Canonical's `SHA256SUMS` beside the Ubuntu WSL image, the hash segment of Microsoft's
//! fixed-version Build Tools download URL (verified by hashing the file), and, for the AWS CLI
//! (which publishes no hashes), the hash of the file downloaded over TLS from
//! `awscli.amazonaws.com`. A mismatch fails the image build.
//!
//! Operating-system packages (apt on Ubuntu) are verified by their archive signatures instead.
//!
//! The NVIDIA driver of the GPU builders ([`NVIDIA_GRID`]) is pinned by its S3 object version
//! in AWS's driver bucket for EC2 (an object version never changes) and by its SHA-256 (read on
//! a builder; AWS publishes none): the client uses the farm's copy only when S3 reports that
//! SHA-256 for it, and the builder checks the SHA-256 and NVIDIA's Authenticode signature before
//! it installs it.

use super::Os;

/// One pinned download.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Download {
    /// Tool name, for logs.
    pub name: &'static str,
    /// Version.
    pub version: &'static str,
    /// HTTPS URL.
    pub url: &'static str,
    /// Lowercase hex SHA-256 of the file.
    pub sha256: &'static str,
}

/// The pinned downloads of one OS's image.
#[derive(Clone, Copy, Debug)]
pub struct Pins {
    /// AWS CLI v2 (zip on Linux, MSI on Windows).
    pub aws_cli: Download,
    /// `rustup-init`.
    pub rustup_init: Download,
    /// `cargo-nextest` (tar.gz).
    pub nextest: Download,
    /// `cargo-deny` (tar.gz).
    pub deny: Download,
    /// `sccache` (tar.gz).
    pub sccache: Download,
    /// Linux only: PowerShell 7 (tar.gz; Ubuntu's archive has no `pwsh`), for the scenarios
    /// and the runbook of Scenario I on Linux.
    pub linux_pwsh: Option<Download>,
    /// Windows only: the tools only the Windows image has.
    pub windows: Option<WindowsPins>,
}

/// What the `windows-wsl` image adds (`remote ami build --os windows --wsl`): WSL itself and the
/// distribution each `--wsl` run imports for its standard user.
#[derive(Clone, Copy, Debug)]
pub struct WslPins {
    /// The WSL package (MSI) from Microsoft's GitHub releases.
    pub msi: Download,
    /// Ubuntu 24.04 LTS for WSL, Canonical's root file system (tar.gz).
    pub rootfs: Download,
}

/// The WSL package and distribution of the `windows-wsl` image.
pub const WSL: WslPins = WslPins {
    msi: Download {
        name: "WSL",
        version: "3.0.5.0",
        url: "https://github.com/microsoft/WSL/releases/download/3.0.5/wsl.3.0.5.0.x64.msi",
        sha256: "2313efc5873e3f8552f42e77f950fabd913c0289078fa89d2100f3421a525eaa",
    },
    rootfs: Download {
        name: "Ubuntu 24.04 for WSL",
        version: "20240423",
        url: "https://cloud-images.ubuntu.com/wsl/releases/24.04/20240423/ubuntu-noble-wsl-amd64-24.04lts.rootfs.tar.gz",
        sha256: "2a790896740b14d637dbdc583cce1ba081ac53b9e9cdb46dc09a2f73abbd9934",
    },
};

/// One object version in an S3 bucket: what [`NVIDIA_GRID`] names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct S3Object {
    /// Tool name, for logs.
    pub name: &'static str,
    /// The bucket.
    pub bucket: &'static str,
    /// The key.
    pub key: &'static str,
    /// The object version (the bucket keeps versions; a version's content never changes).
    pub version_id: &'static str,
    /// The size in bytes, which the builder checks.
    pub size: u64,
    /// The ETag S3 reports for the version (a multipart upload's: not a hash of the file).
    pub etag: &'static str,
    /// Lowercase hex SHA-256 of the file, checked on the farm's copy and on the builder.
    pub sha256: &'static str,
}

impl S3Object {
    /// The file name: the last part of the key.
    pub fn file_name(&self) -> &'static str {
        self.key.rsplit('/').next().unwrap_or(self.key)
    }
}

/// The NVIDIA GRID driver of the GPU builders (`remote run --desktop --gpu`), for Windows Server
/// 2025 on G4dn, G5, and G6, from AWS's driver bucket for EC2 instances (AWS licenses it for use
/// on EC2; it is the driver AWS documents for graphics on these types). Its version and size
/// as `list-object-versions` reports them (grid-20.2, driver 596.86, 2026-08-14). The bucket
/// is readable by any AWS account, not by the builders' role: the run's client copies this
/// version into the farm's bucket (`bundles/`, which builders may read and not write) and uses
/// the copy only when S3 reports its SHA-256 as pinned, and the builder checks the SHA-256 and
/// NVIDIA's Authenticode signature before it installs it.
pub const NVIDIA_GRID: S3Object = S3Object {
    name: "NVIDIA GRID driver",
    bucket: "ec2-windows-nvidia-drivers",
    key: "grid-20.2/596.86__grid_win10_win11_server2022_server2025_dch_64bit_international_aws_swl.exe",
    version_id: "w1r6WqhUSf11po1LklM3nywhLykXeavP",
    size: 748_151_912,
    etag: "65dc23a5d3989f0ab34e3861fec1504e-90",
    // Read on a builder from the farm's copy (made from this version only while it had the
    // pinned ETag), run 20261122-234345-52e5.
    sha256: "e847099942f9e17e859fc151e725aeab9d23639c54d976a651732691b5fca6a1",
};

/// The downloads only the Windows image has.
#[derive(Clone, Copy, Debug)]
pub struct WindowsPins {
    /// Git for Windows, with Git Bash (the bash of Scenarios F and G, spec §18).
    pub git: Download,
    /// PowerShell 7 (MSI).
    pub pwsh: Download,
    /// The Visual Studio Build Tools bootstrapper of a fixed version.
    pub vs: Download,
    /// Neovim (zip), for Scenario D (spec §18: `nvim notes.txt`).
    pub neovim: Download,
    /// Python 3 (python.org's installer), for Scenario E (spec §18: `python`).
    pub python: Download,
}

#[cfg(test)]
impl WindowsPins {
    /// Every download, in the order the bake installs them.
    pub fn all(&self) -> [Download; 5] {
        [self.git, self.pwsh, self.vs, self.neovim, self.python]
    }
}

/// Where python.org's installer puts Python `version` for all users:
/// `C:\Program Files\Python<major><minor>` (`3.14.10` → `Python314`).
pub fn python_home(version: &str) -> String {
    let mut parts = version.split('.');
    let major = parts.next().unwrap_or_default();
    let minor = parts.next().unwrap_or_default();
    format!(r"C:\Program Files\Python{major}{minor}")
}

/// The pins for `os`.
pub fn for_os(os: Os) -> Pins {
    match os {
        Os::LinuxArm64 => Pins {
            aws_cli: Download {
                name: "AWS CLI",
                version: "2.40.3",
                url: "https://awscli.amazonaws.com/awscli-exe-linux-aarch64-2.40.3.zip",
                sha256: "4c5f080c6c294eb0da77734c4520f5b5089cf45a4ee757ca34ddf7f9e512e66a",
            },
            rustup_init: Download {
                name: "rustup-init",
                version: "1.29.3",
                url: "https://static.rust-lang.org/rustup/archive/1.29.3/aarch64-unknown-linux-gnu/rustup-init",
                sha256: "9f608c142e0e38a78957d0661ba1dfaf0b6fb37184cfaa4b9a0aa57af6184282",
            },
            nextest: Download {
                name: "cargo-nextest",
                version: "0.9.151",
                url: "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.151/cargo-nextest-0.9.151-aarch64-unknown-linux-gnu.tar.gz",
                sha256: "3e35e8f6913af92558ba09d7155f74e35dd1f0024ef3cd891637433ae4eacbdd",
            },
            deny: Download {
                name: "cargo-deny",
                version: "0.20.2",
                url: "https://github.com/EmbarkStudios/cargo-deny/releases/download/0.20.2/cargo-deny-0.20.2-aarch64-unknown-linux-musl.tar.gz",
                sha256: "995c82be0defc7a025cae49a2aa2644ce8245c9a3318fc4103907c6a285e8c7d",
            },
            sccache: Download {
                name: "sccache",
                version: "0.19.0",
                url: "https://github.com/mozilla/sccache/releases/download/v0.19.0/sccache-v0.19.0-aarch64-unknown-linux-musl.tar.gz",
                sha256: "3e47fc4a71b1ddd1b4294a0de9d34498922fdf41e3cd0bda5df3954e3d6deb9d",
            },
            linux_pwsh: Some(Download {
                name: "PowerShell",
                version: "7.6.9",
                url: "https://github.com/PowerShell/PowerShell/releases/download/v7.6.9/powershell-7.6.9-linux-arm64.tar.gz",
                sha256: "02eb9991af447c7e7fe881acde195961afd397c40b8eb1c2b3856b84ec2d85f2",
            }),
            windows: None,
        },
        Os::LinuxX64 => Pins {
            aws_cli: Download {
                name: "AWS CLI",
                version: "2.40.3",
                url: "https://awscli.amazonaws.com/awscli-exe-linux-x86_64-2.40.3.zip",
                sha256: "4770c06c4ecfc8ba94b60d89e6c7018ab7ea2cf5341b1ef05f6f93c5d6e8b705",
            },
            rustup_init: Download {
                name: "rustup-init",
                version: "1.29.3",
                url: "https://static.rust-lang.org/rustup/archive/1.29.3/x86_64-unknown-linux-gnu/rustup-init",
                sha256: "b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55",
            },
            nextest: Download {
                name: "cargo-nextest",
                version: "0.9.151",
                url: "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.151/cargo-nextest-0.9.151-x86_64-unknown-linux-gnu.tar.gz",
                sha256: "1d4ce302b820c41f4b89c5fb9bce45f0f0c94882c1cf08fc360caf08be6e7df4",
            },
            deny: Download {
                name: "cargo-deny",
                version: "0.20.2",
                url: "https://github.com/EmbarkStudios/cargo-deny/releases/download/0.20.2/cargo-deny-0.20.2-x86_64-unknown-linux-musl.tar.gz",
                sha256: "9f12ed4c49936e09b48bf862b595cde2fe64fcbd9d74dfacac6131ca824c8d5f",
            },
            sccache: Download {
                name: "sccache",
                version: "0.19.0",
                url: "https://github.com/mozilla/sccache/releases/download/v0.19.0/sccache-v0.19.0-x86_64-unknown-linux-musl.tar.gz",
                sha256: "aa73c7270c997894038c0d8f0d297865f57569e1687883322bc431713d4bb9dd",
            },
            linux_pwsh: Some(Download {
                name: "PowerShell",
                version: "7.6.9",
                url: "https://github.com/PowerShell/PowerShell/releases/download/v7.6.9/powershell-7.6.9-linux-x64.tar.gz",
                sha256: "1da6d6d6035d651f20e70ddee7c4c15ac6ab8b9fb40ee92240d91263f28a884b",
            }),
            windows: None,
        },
        Os::Windows => Pins {
            aws_cli: Download {
                name: "AWS CLI",
                version: "2.40.3",
                url: "https://awscli.amazonaws.com/AWSCLIV2-2.40.3.msi",
                sha256: "14238c3be84a2a74f7b7503631e104702ff863a2b1eadc7646524b995bdddff8",
            },
            rustup_init: Download {
                name: "rustup-init",
                version: "1.29.3",
                url: "https://static.rust-lang.org/rustup/archive/1.29.3/x86_64-pc-windows-msvc/rustup-init.exe",
                sha256: "38027d51d69a5d05493627a0634dbea52d6cd793c8f072d2373d3f4163eec7db",
            },
            nextest: Download {
                name: "cargo-nextest",
                version: "0.9.151",
                url: "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.151/cargo-nextest-0.9.151-x86_64-pc-windows-msvc.tar.gz",
                sha256: "e51bdb4b5883df48f335381b287378edb244318fac65ae0adaf6b9e69298246b",
            },
            deny: Download {
                name: "cargo-deny",
                version: "0.20.2",
                url: "https://github.com/EmbarkStudios/cargo-deny/releases/download/0.20.2/cargo-deny-0.20.2-x86_64-pc-windows-msvc.tar.gz",
                sha256: "975a22143262fd27476d19ee00c7af67978426e40e1dee94eed6bbade1cf87dc",
            },
            sccache: Download {
                name: "sccache",
                version: "0.19.0",
                url: "https://github.com/mozilla/sccache/releases/download/v0.19.0/sccache-v0.19.0-x86_64-pc-windows-msvc.tar.gz",
                sha256: "130e4f8eb672e76590e9993c2ab890c4763b88238577bb11d8062158c7698353",
            },
            linux_pwsh: None,
            windows: Some(WindowsPins {
                git: Download {
                    name: "Git for Windows",
                    version: "2.56.0.windows.4",
                    url: "https://github.com/git-for-windows/git/releases/download/v2.56.0.windows.4/Git-2.56.0.4-64-bit.exe",
                    sha256: "4961a4a8cc778d8b6e00a5819e5fe4d078b754555aff7aedc2d77a5d74c2de80",
                },
                pwsh: Download {
                    name: "PowerShell",
                    version: "7.6.9",
                    url: "https://github.com/PowerShell/PowerShell/releases/download/v7.6.9/PowerShell-7.6.9-win-x64.msi",
                    sha256: "50d33c7494aaf82b987cfd4de3f232d04f91fdd4c0deeca8a669cced3e7cf8f9",
                },
                vs: Download {
                    name: "Visual Studio Build Tools",
                    version: "17.14.44",
                    url: "https://download.visualstudio.microsoft.com/download/pr/6bd63d7f-1818-4e03-a552-9feb11496c19/5dc747350fb0589f908915c7b5fa52ec22d22b37ae2e5f4964d83519667498b2/vs_BuildTools.exe",
                    sha256: "5dc747350fb0589f908915c7b5fa52ec22d22b37ae2e5f4964d83519667498b2",
                },
                neovim: Download {
                    name: "Neovim",
                    version: "0.12.6",
                    url: "https://github.com/neovim/neovim/releases/download/v0.12.6/nvim-win64.zip",
                    sha256: "4e12b7103b601ffc8f25954b4da100f339faa73dccb69a5b135e897fa3d893ed",
                },
                python: Download {
                    name: "Python",
                    version: "3.14.10",
                    url: "https://www.python.org/ftp/python/3.14.10/python-3.14.10-amd64.exe",
                    sha256: "92480239264744fe0386a1bd8275786fefa126e3129e56a68e22b52c73329965",
                },
            }),
        },
    }
}

/// The Visual C++ runtime's redistributable files of the pinned Build Tools, below the Build
/// Tools' installation directory (a trial build ships from here what its programs import).
pub const VC_REDIST: &str = r"VC\Redist\MSVC\14.44.35112\x64\Microsoft.VC143.CRT";

/// The libraries of [`VC_REDIST`] a trial build may ship, lower case, with their SHA-256 (read
/// with `sha256sum` on a builder of the image with the pinned Build Tools, run
/// 20261120-011859-fc66); the build and the download both check them.
pub const VC_RUNTIME: &[(&str, &str)] = &[
    ("concrt140.dll", "2405355f0a58067b258f8df33c327e3a3d716eaac5a3a5aebb757842d85bd376"),
    ("msvcp140.dll", "0f885b509a685d2bbfa652fed26b5fb31d88fbdab0a978c641d1c7b8aa460aa9"),
    ("msvcp140_1.dll", "bfad5aef4c63a669e3c140655cdfdf395b6c979b400a447bd5dcb65ed8826c3d"),
    ("msvcp140_2.dll", "3ea06f0ee098b4823cb79599df3780e7f23cce52c19aac31d2a0d47efe33a5e9"),
    (
        "msvcp140_atomic_wait.dll",
        "640b2aefced484d0368eea5bdd06addd0658a3a70a49256e560d6923b404a479",
    ),
    (
        "msvcp140_codecvt_ids.dll",
        "f2069a52880ec885ee7f0511186100eb7fada0411a2b4948fafea7735b878a18",
    ),
    ("vccorlib140.dll", "19839407c3fdbc824e5bce189bf68ddf8097f12ec28b757797ffa0415c144ddd"),
    ("vcruntime140.dll", "d5e4d9a3e835fa679450145d6a7d94e36573a509317111904d9b3712c30d9066"),
    ("vcruntime140_1.dll", "1f2d41c4aa5db0bc33ebf7b66d72943a817d7ce6cbe880502a9403823633093f"),
    (
        "vcruntime140_threads.dll",
        "219915cf20822f34d5e7c1fdd4e21ae7f3396881096c51036225fb8f84b47afa",
    ),
];

/// The Visual Studio Build Tools workloads of the Windows image: the MSVC x64 and ARM64
/// compilers and a Windows 11 SDK (targets `x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc`).
/// The compilers bring `dumpbin` and the Visual C++ runtime's redistributable files, which a
/// trial build lists and ships (`remote try`).
pub const VS_COMPONENTS: &[&str] = &[
    "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
    "Microsoft.VisualStudio.Component.VC.Tools.ARM64",
    "Microsoft.VisualStudio.Component.Windows11SDK.26100",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn all(os: Os) -> Vec<Download> {
        let p = for_os(os);
        let mut list = vec![p.aws_cli, p.rustup_init, p.nextest, p.deny, p.sccache];
        list.extend(p.linux_pwsh);
        list.extend(p.windows.iter().flat_map(WindowsPins::all));
        if os == Os::Windows {
            list.extend([WSL.msi, WSL.rootfs]);
        }
        list
    }

    #[test]
    fn linux_images_get_powershell_and_the_wsl_image_wsl_and_ubuntu_for_x64() {
        assert!(for_os(Os::Windows).linux_pwsh.is_none());
        for os in [Os::LinuxArm64, Os::LinuxX64] {
            let pwsh = for_os(os).linux_pwsh.unwrap();
            // The same PowerShell as on Windows.
            assert_eq!(pwsh.version, for_os(Os::Windows).windows.unwrap().pwsh.version);
            assert!(pwsh.url.ends_with(&format!(
                "-linux-{}.tar.gz",
                match os {
                    Os::LinuxArm64 => "arm64",
                    _ => "x64",
                }
            )));
        }
        assert!(WSL.msi.url.ends_with(&format!("/wsl.{}.x64.msi", WSL.msi.version)));
        assert!(
            WSL.rootfs.url.contains("/wsl/releases/24.04/") && WSL.rootfs.url.contains("amd64")
        );
        assert!(WSL.rootfs.url.ends_with(".tar.gz"), "wsl --import takes a tar");
    }

    #[test]
    fn the_gpu_driver_is_one_fixed_object_version_of_aws_driver_bucket() {
        assert_eq!(NVIDIA_GRID.bucket, "ec2-windows-nvidia-drivers");
        assert!(!NVIDIA_GRID.key.starts_with("latest/"), "a versioned folder, not latest/");
        assert!(NVIDIA_GRID.key.contains("server2025"));
        assert_eq!(NVIDIA_GRID.version_id.len(), 32);
        const { assert!(NVIDIA_GRID.size > 100 << 20) };
        // Pinned by its SHA-256 too, as every download of the farm.
        assert_eq!(NVIDIA_GRID.sha256.len(), 64);
        assert!(NVIDIA_GRID.sha256.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_eq!(
            NVIDIA_GRID.file_name(),
            "596.86__grid_win10_win11_server2022_server2025_dch_64bit_international_aws_swl.exe"
        );
    }

    #[test]
    fn the_windows_image_has_the_scenario_tools_for_x64() {
        let windows = for_os(Os::Windows).windows.unwrap();
        // Scenario D (nvim), E (python), F and G (Git Bash).
        assert!(windows.neovim.url.ends_with("/nvim-win64.zip"));
        assert!(
            windows.python.url.ends_with(&format!("python-{}-amd64.exe", windows.python.version))
        );
        assert!(windows.git.url.ends_with("-64-bit.exe"));
        assert_eq!(python_home(windows.python.version), r"C:\Program Files\Python314");
        assert_eq!(python_home("3.9.1"), r"C:\Program Files\Python39");
        let names: Vec<&str> = windows.all().iter().map(|d| d.name).collect();
        assert_eq!(
            names,
            ["Git for Windows", "PowerShell", "Visual Studio Build Tools", "Neovim", "Python"]
        );
    }

    #[test]
    fn every_download_is_https_and_pinned_by_a_full_sha256() {
        for os in Os::ALL {
            for d in all(os) {
                assert!(d.url.starts_with("https://"), "{}", d.url);
                assert_eq!(d.sha256.len(), 64, "{}", d.name);
                assert!(d.sha256.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
                assert!(
                    d.url.contains(d.version) || d.name == "Visual Studio Build Tools",
                    "{}",
                    d.url
                );
            }
        }
    }

    #[test]
    fn each_os_gets_binaries_for_its_own_architecture() {
        // PowerShell names the architectures arm64 and x64.
        for d in all(Os::LinuxArm64) {
            assert!(d.url.contains("aarch64") || d.url.contains("-linux-arm64."), "{}", d.url);
        }
        for d in all(Os::LinuxX64) {
            assert!(d.url.contains("x86_64") || d.url.contains("-linux-x64."), "{}", d.url);
        }
        assert!(for_os(Os::Windows).windows.is_some());
        assert!(for_os(Os::LinuxArm64).windows.is_none());
    }
}
