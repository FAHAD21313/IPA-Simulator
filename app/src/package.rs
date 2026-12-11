use std::io::{Cursor, Read};

use plist::Value;

use crate::error::{AppError, AppResult};

#[derive(Debug, Clone)]
pub struct EmbeddedFramework {
    pub name: String,
    pub size: u64,
}

#[derive(Debug)]
pub struct Package {
    pub bundle_id: String,
    pub executable: String,
    pub version: String,
    pub build: String,
    pub minimum_os: String,
    pub executable_bytes: Vec<u8>,
    pub embedded_frameworks: Vec<EmbeddedFramework>,
    pub framework_binaries: Vec<(String, Vec<u8>)>,
    /// UIApplicationSceneManifest has UISceneConfigurations.
    pub has_scene_configurations: bool,
    /// Default scene configuration's delegate class name, if any.
    pub scene_delegate_class: Option<String>,
    /// Raw Assets.car bytes (empty when the bundle has none).
    pub assets_car_bytes: Vec<u8>,
}

fn plist_string(dict: &plist::Dictionary, key: &str) -> Option<String> {
    match dict.get(key)? {
        Value::String(s) => Some(s.clone()),
        Value::Integer(i) => Some(i.as_signed().map_or_else(
            || i.as_unsigned().map_or_else(String::new, |v| v.to_string()),
            |v| v.to_string(),
        )),
        Value::Real(r) => Some(r.to_string()),
        _ => None,
    }
}

/// Read an IPA from `path`: locate `Payload/*.app`, parse its `Info.plist`,
/// collect the embedded frameworks and return the main executable's bytes.
pub fn load_package(path: &str) -> AppResult<Package> {
    let bytes = std::fs::read(path).map_err(|source| AppError::Io {
        path: path.to_string(),
        source,
    })?;
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| AppError::InvalidZip {
            path: path.to_string(),
        })?;

    let mut app_dir: Option<String> = None;
    let mut embedded: Vec<EmbeddedFramework> = Vec::new();
    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(|_| AppError::InvalidZip {
            path: path.to_string(),
        })?;
        let name = entry.name().to_string();
        let parts: Vec<&str> = name.split('/').collect();
        if parts.len() == 3
            && parts[0] == "Payload"
            && parts[1].ends_with(".app")
            && parts[2] == "Info.plist"
            && app_dir.is_none()
        {
            let dir = format!("{}/{}", parts[0], parts[1]);
            app_dir = Some(dir);
        }
        if entry.name().ends_with('/') {
            continue;
        }
        if parts.len() == 5
            && parts[0] == "Payload"
            && parts[2] == "Frameworks"
            && parts[3].ends_with(".framework")
            && parts[4] == parts[3].strip_suffix(".framework").unwrap_or("")
        {
            embedded.push(EmbeddedFramework {
                name: parts[4].to_string(),
                size: entry.size(),
            });
        }
    }
    embedded.sort_by(|a, b| a.name.cmp(&b.name));

    let Some(app_dir) = app_dir else {
        return Err(AppError::NoBundle {
            path: path.to_string(),
        });
    };

    let read_entry =
        |archive: &mut zip::ZipArchive<Cursor<Vec<u8>>>, entry_name: &str| -> AppResult<Vec<u8>> {
            let mut entry = archive
                .by_name(entry_name)
                .map_err(|_| AppError::NoBundle {
                    path: path.to_string(),
                })?;
            let mut buf = Vec::with_capacity(entry.size() as usize);
            entry
                .read_to_end(&mut buf)
                .map_err(|_| AppError::InvalidZip {
                    path: path.to_string(),
                })?;
            Ok(buf)
        };

    let plist_bytes = read_entry(&mut archive, &format!("{app_dir}/Info.plist"))?;
    let value = Value::from_reader(Cursor::new(&plist_bytes)).map_err(|_| AppError::NoBundle {
        path: path.to_string(),
    })?;
    let Some(dict) = value.as_dictionary() else {
        return Err(AppError::NoBundle {
            path: path.to_string(),
        });
    };

    let executable =
        plist_string(dict, "CFBundleExecutable").ok_or_else(|| AppError::NoBundle {
            path: path.to_string(),
        })?;
    // Scene manifest: presence of UIApplicationSceneManifest opts
    // the app into the scene-based life cycle (UIKit then calls
    // configurationForConnectingScene even when no configurations
    // are listed, e.g. Stremio). UISceneConfigurations, when
    // present, maps names to dicts with UISceneDelegateClassName.
    let manifest = dict
        .get("UIApplicationSceneManifest")
        .and_then(Value::as_dictionary);
    let (has_scene_configurations, scene_delegate_class) = match manifest {
        Some(m) => {
            let delegate = m
                .get("UISceneConfigurations")
                .and_then(Value::as_dictionary)
                .and_then(|configs| {
                    configs
                        .values()
                        .filter_map(Value::as_dictionary)
                        .find_map(|c| plist_string(c, "UISceneDelegateClassName"))
                });
            (true, delegate)
        }
        None => (false, None),
    };
    let mut pkg = Package {
        bundle_id: plist_string(dict, "CFBundleIdentifier").unwrap_or_default(),
        version: plist_string(dict, "CFBundleShortVersionString").unwrap_or_default(),
        build: plist_string(dict, "CFBundleVersion").unwrap_or_default(),
        minimum_os: plist_string(dict, "MinimumOSVersion").unwrap_or_default(),
        executable_bytes: Vec::new(),
        embedded_frameworks: embedded,
        framework_binaries: Vec::new(),
        executable: executable.clone(),
        has_scene_configurations,
        scene_delegate_class,
        assets_car_bytes: Vec::new(),
    };
    pkg.assets_car_bytes =
        read_entry(&mut archive, &format!("{app_dir}/Assets.car")).unwrap_or_default();
    pkg.executable_bytes = read_entry(&mut archive, &format!("{app_dir}/{executable}"))?;
    let mut binaries = Vec::new();
    for fw in &pkg.embedded_frameworks {
        let entry_name = format!("{app_dir}/Frameworks/{}.framework/{}", fw.name, fw.name);
        binaries.push((fw.name.clone(), read_entry(&mut archive, &entry_name)?));
    }
    pkg.framework_binaries = binaries;
    Ok(pkg)
}
