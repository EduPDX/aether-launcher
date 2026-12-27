//! "Jogar": garante Java + vanilla + Forge/NeoForge + assets e inicia o jogo.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use futures_util::StreamExt;
use serde::Serialize;
use tauri::Emitter;

use crate::{app_data, client, fetch_manifest, java, minecraft, JAVA_MAJOR_DEFAULT};
use minecraft::{collect_libraries, download_to, fetch_json, ModLoader};

#[derive(Serialize, Clone)]
struct PlayProgress {
    stage: String,
    detail: String,
    done: usize,
    total: usize,
}

fn emit(app: &tauri::AppHandle, stage: &str, detail: &str, done: usize, total: usize) {
    let _ = app.emit(
        "play-progress",
        PlayProgress { stage: stage.into(), detail: detail.into(), done, total },
    );
}

/// Memória da JVM quando o jogador não escolheu um valor.
///
/// 4 GB fixos matavam modpack grande ainda carregando: com 452 mods o jogo
/// morria com `OutOfMemoryError` antes do menu. O teto de 60% da RAM existe
/// para o Windows não ir para o disco e travar tudo num PC de 8 GB.
fn default_memory_mb(mods: usize, total_ram_mb: u64) -> u32 {
    const BASE: u64 = 4096;
    let wanted = if mods >= 300 { 8192 } else { BASE };
    wanted.min(total_ram_mb * 6 / 10).max(BASE) as u32
}

fn count_mods(game_dir: &Path) -> usize {
    std::fs::read_dir(game_dir.join("mods")).map_or(0, |entries| {
        entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("jar")))
            .count()
    })
}

async fn ensure_vanilla(
    app: &tauri::AppHandle,
    http: &reqwest::Client,
    game_dir: &Path,
    mc: &str,
) -> Result<serde_json::Value, String> {
    emit(app, "meta", &format!("Minecraft {mc}"), 0, 0);
    let vdir = game_dir.join("versions").join(mc);
    let vjson_path = vdir.join(format!("{mc}.json"));
    if !vjson_path.is_file() {
        let manifest = fetch_json(http, minecraft::VERSION_MANIFEST_URL)
            .await
            .map_err(|e| e.to_string())?;
        let entry = manifest["versions"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|v| v["id"].as_str() == Some(mc))
            .cloned()
            .ok_or(format!("versão {mc} não existe no manifesto da Mojang"))?;
        let url = entry["url"].as_str().ok_or("manifesto sem url")?.to_string();
        let sha1 = entry["sha1"].as_str().map(String::from);
        download_to(http, &url, &vjson_path, sha1.as_deref())
            .await
            .map_err(|e| e.to_string())?;
    }
    let version: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&vjson_path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;

    emit(app, "client", "client.jar", 0, 0);
    let client_jar = vdir.join(format!("{mc}.jar"));
    if let Some(url) = version.pointer("/downloads/client/url").and_then(|u| u.as_str()) {
        let sha1 = version.pointer("/downloads/client/sha1").and_then(|s| s.as_str());
        download_to(http, url, &client_jar, sha1).await.map_err(|e| e.to_string())?;
    }

    let libs = collect_libraries(&version);
    let total = libs.len();
    let mut done = 0usize;
    {
        let mut stream = futures_util::stream::iter(libs.into_iter().map(|lib| {
            let http = http.clone();
            let dest = game_dir.join("libraries").join(&lib.path);
            async move { download_to(&http, &lib.url, &dest, lib.sha1.as_deref()).await }
        }))
        .buffer_unordered(8);
        while let Some(result) = stream.next().await {
            result.map_err(|e| e.to_string())?;
            done += 1;
            if done.is_multiple_of(10) || done == total {
                emit(app, "libraries", "bibliotecas", done, total);
            }
        }
    }

    let index_id = version
        .pointer("/assetIndex/id")
        .and_then(|i| i.as_str())
        .unwrap_or("legacy")
        .to_string();
    let index_path = game_dir.join("assets").join("indexes").join(format!("{index_id}.json"));
    if let Some(url) = version.pointer("/assetIndex/url").and_then(|u| u.as_str()) {
        let sha1 = version.pointer("/assetIndex/sha1").and_then(|s| s.as_str());
        download_to(http, url, &index_path, sha1).await.map_err(|e| e.to_string())?;
    }
    let index: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&index_path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    let objects: Vec<(String, u64)> = index["objects"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(_, o)| Some((o["hash"].as_str()?.to_string(), o["size"].as_u64().unwrap_or(0))))
        .collect();
    let total = objects.len();
    let mut done = 0usize;
    {
        let mut stream = futures_util::stream::iter(objects.into_iter().map(|(hash, size)| {
            let http = http.clone();
            let dest = game_dir.join("assets").join("objects").join(&hash[..2]).join(&hash);
            async move {
                if dest.is_file()
                    && tokio::fs::metadata(&dest).await.map(|m| m.len()).unwrap_or(0) == size
                {
                    return Ok(false);
                }
                let url = format!("{}/{}/{}", minecraft::RESOURCES_URL, &hash[..2], hash);
                download_to(&http, &url, &dest, Some(&hash)).await
            }
        }))
        .buffer_unordered(16);
        while let Some(result) = stream.next().await {
            result.map_err(|e| e.to_string())?;
            done += 1;
            if done.is_multiple_of(100) || done == total {
                emit(app, "assets", "assets do jogo", done, total);
            }
        }
    }

    Ok(version)
}

async fn ensure_loader(
    app: &tauri::AppHandle,
    http: &reqwest::Client,
    game_dir: &Path,
    java_exe: &Path,
    mc: &str,
    loader: ModLoader,
    loader_version: &str,
) -> Result<serde_json::Value, String> {
    let id = loader.version_id(mc, loader_version);
    let label = loader.label();
    let vjson_path = game_dir.join("versions").join(&id).join(format!("{id}.json"));
    if !vjson_path.is_file() {
        emit(app, "forge", &format!("instalando {label} {loader_version} (pode demorar)"), 0, 0);
        let installer =
            game_dir.join(".aether-cache").join(loader.installer_name(mc, loader_version));
        download_to(http, &loader.installer_url(mc, loader_version), &installer, None)
            .await
            .map_err(|e| e.to_string())?;
        let (java2, inst2, dir2) =
            (java_exe.to_path_buf(), installer.clone(), game_dir.to_path_buf());
        tauri::async_runtime::spawn_blocking(move || {
            minecraft::run_loader_installer(&java2, &inst2, &dir2)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        if !vjson_path.is_file() {
            return Err(format!("instalador do {label} não gerou {id}.json"));
        }
    }
    serde_json::from_str(&std::fs::read_to_string(&vjson_path).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn play(
    app: tauri::AppHandle,
    server: String,
    profile_id: String,
    dir: String,
    username: String,
    memory_mb: Option<u32>,
    quick_play: Option<String>,
) -> Result<serde_json::Value, String> {
    let username = username.trim().to_string();
    if username.len() < 3
        || username.len() > 16
        || !username.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err("nome de jogador inválido (3–16 caracteres: letras, números ou _)".into());
    }
    let game_dir = PathBuf::from(&dir);
    let http = client();
    let data = app_data(&app)?;

    let (_, manifest_meta) = fetch_manifest(&http, &server, &profile_id).await?;
    let game = manifest_meta.game.clone().ok_or(
        "o servidor ainda não publicou a versão do jogo — peça ao admin para republicar o perfil",
    )?;
    let mc = game.minecraft.ok_or("manifesto sem versão do Minecraft")?;
    // Antes de baixar o jogo: se não dá para abrir com os mods, avisa já.
    let loader = match ModLoader::from_manifest(game.loader.as_deref())
        .map_err(|e| e.to_string())?
    {
        Some(loader) => {
            let version = game.loader_version.ok_or(format!(
                "o servidor não informou a versão do {} — peça ao admin para republicar o perfil",
                loader.label()
            ))?;
            Some((loader, version))
        }
        None => None,
    };

    let vanilla = ensure_vanilla(&app, &http, &game_dir, &mc).await?;

    // Cada versão do Minecraft exige um Java próprio (1.20.1 → 17, 1.21+ → 21,
    // as mais novas → 25). O manifesto da Mojang diz qual em javaVersion; sem ler
    // isso o launcher ficava preso no 17 e as versões novas não abriam — era o que
    // barrava o upgrade de versão pelo servidor.
    let java_major = vanilla
        .pointer("/javaVersion/majorVersion")
        .and_then(|v| v.as_u64())
        .map(|m| m as u8)
        .unwrap_or(JAVA_MAJOR_DEFAULT);
    emit(&app, "java", &format!("verificando Java {java_major}"), 0, 0);
    let java_info = match java::managed_java(&data, java_major) {
        Some(info) => info,
        None => {
            emit(&app, "java", &format!("baixando Java {java_major}"), 0, 0);
            java::install(&data, java_major, |_, _| {})
                .await
                .map_err(|e| e.to_string())?
        }
    };
    let java_exe = PathBuf::from(&java_info.path);
    let (version, version_id) = match loader {
        Some((loader, lv)) => {
            let ljson = ensure_loader(&app, &http, &game_dir, &java_exe, &mc, loader, &lv).await?;
            for lib in collect_libraries(&ljson) {
                let dest = game_dir.join("libraries").join(&lib.path);
                download_to(&http, &lib.url, &dest, lib.sha1.as_deref())
                    .await
                    .map_err(|e| e.to_string())?;
            }
            let id = ljson["id"]
                .as_str()
                .unwrap_or(&loader.version_id(&mc, &lv))
                .to_string();
            (minecraft::merge_versions(&vanilla, &ljson), id)
        }
        None => (vanilla.clone(), mc.clone()),
    };

    emit(&app, "launch", "montando o jogo", 0, 0);
    // Com Forge o jar precisa levar o nome da versão lançada (ver ignoreList).
    let client_jar =
        minecraft::ensure_client_jar(&game_dir, &mc, &version_id).map_err(|e| e.to_string())?;
    let natives = game_dir.join("natives");
    std::fs::create_dir_all(&natives).map_err(|e| e.to_string())?;
    // Extrai os natives do LWJGL (senão o jogo fecha na hora com o Forge).
    minecraft::extract_natives(&version, &game_dir.join("libraries"), &natives)
        .map_err(|e| e.to_string())?;
    let cp = minecraft::classpath(&version, &game_dir, &client_jar);
    let assets_root = game_dir.join("assets");
    let index_id = version
        .pointer("/assetIndex/id")
        .and_then(|i| i.as_str())
        .unwrap_or("legacy");

    let vars: HashMap<&str, String> = HashMap::from([
        ("auth_player_name", username.clone()),
        ("version_name", version_id.clone()),
        ("game_directory", game_dir.to_string_lossy().into_owned()),
        ("assets_root", assets_root.to_string_lossy().into_owned()),
        ("assets_index_name", index_id.to_string()),
        ("auth_uuid", minecraft::offline_uuid(&username)),
        ("auth_access_token", "aether-offline".into()),
        ("clientid", "aether".into()),
        ("auth_xuid", "0".into()),
        ("user_type", "legacy".into()),
        ("version_type", "release".into()),
        ("natives_directory", natives.to_string_lossy().into_owned()),
        ("launcher_name", "aether-launcher".into()),
        ("launcher_version", env!("CARGO_PKG_VERSION").into()),
        ("classpath", cp.clone()),
        (
            "classpath_separator",
            if cfg!(windows) { ";".to_string() } else { ":".to_string() },
        ),
        (
            "library_directory",
            game_dir.join("libraries").to_string_lossy().into_owned(),
        ),
    ]);

    let memory_mb = memory_mb.unwrap_or_else(|| {
        let mut sys = sysinfo::System::new();
        sys.refresh_memory();
        default_memory_mb(count_mods(&game_dir), sys.total_memory() / 1024 / 1024)
    });
    let mut args: Vec<String> = vec![format!("-Xmx{memory_mb}M")];
    let jvm_args = minecraft::resolve_arguments(version.pointer("/arguments/jvm"), &vars);
    if jvm_args.is_empty() {
        args.push("-cp".into());
        args.push(cp);
    } else {
        args.extend(jvm_args);
    }
    args.push(version["mainClass"].as_str().ok_or("version json sem mainClass")?.to_string());
    args.extend(minecraft::resolve_arguments(version.pointer("/arguments/game"), &vars));

    // Auto-join: entra direto no servidor pulando o menu (Minecraft 1.20+).
    if let Some(addr) = quick_play.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--quickPlayMultiplayer".into());
        args.push(addr.to_string());
    }

    // Captura toda a saída do jogo num log (essencial para diagnóstico).
    let log_dir = game_dir.join("logs");
    std::fs::create_dir_all(&log_dir).map_err(|e| e.to_string())?;
    let log_path = log_dir.join("aether-game.log");
    let out_file = std::fs::File::create(&log_path).map_err(|e| e.to_string())?;
    let err_file = out_file.try_clone().map_err(|e| e.to_string())?;

    let mut cmd = std::process::Command::new(&java_exe);
    cmd.args(&args)
        .current_dir(&game_dir)
        .stdout(std::process::Stdio::from(out_file))
        .stderr(std::process::Stdio::from(err_file));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW — sem console, mas com log
    }
    let mut child = cmd.spawn().map_err(|e| format!("falha ao iniciar o jogo: {e}"))?;
    let pid = child.id();

    // Se o jogo fechar nos primeiros segundos, foi um crash de inicialização:
    // lê o fim do log e devolve o motivo real em vez de "Bom jogo!".
    for _ in 0..14 {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        if let Ok(Some(status)) = child.try_wait() {
            let tail = read_tail(&log_path, 45);
            return Err(format!(
                "O jogo fechou logo após abrir (código {}). Log em {}.\n\n--- fim do log do jogo ---\n{}",
                status.code().map(|c| c.to_string()).unwrap_or_else(|| "?".into()),
                log_path.display(),
                tail
            ));
        }
    }

    emit(&app, "running", "jogo iniciado", 1, 1);

    // Passou da inicialização, mas o jogo ainda pode cair carregando mods.
    // Acompanha em segundo plano e avisa com o fim do log se isso acontecer.
    let app_bg = app.clone();
    let log_bg = log_path.clone();
    tauri::async_runtime::spawn(async move {
        let mut child = child;
        for _ in 0..900 {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            match child.try_wait() {
                Ok(Some(status)) => {
                    let code = status.code().unwrap_or(-1);
                    let detail = if code == 0 {
                        "o jogo foi fechado".to_string()
                    } else {
                        format!(
                            "o jogo fechou com erro (código {code}):\n{}",
                            read_tail(&log_bg, 40)
                        )
                    };
                    let _ = app_bg.emit(
                        "play-progress",
                        PlayProgress { stage: "closed".into(), detail, done: 0, total: 0 },
                    );
                    return;
                }
                Ok(None) => {}
                Err(_) => return,
            }
        }
    });

    Ok(serde_json::json!({ "version": version_id, "pid": pid }))
}

fn read_tail(path: &std::path::Path, lines: usize) -> String {
    match std::fs::read_to_string(path) {
        Ok(content) => {
            let all: Vec<&str> = content.lines().collect();
            let start = all.len().saturating_sub(lines);
            all[start..].join("\n")
        }
        Err(_) => "(não foi possível ler o log do jogo)".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::default_memory_mb;

    #[test]
    fn modpack_grande_ganha_mais_memoria() {
        assert_eq!(default_memory_mb(452, 32_000), 8192);
        assert_eq!(default_memory_mb(176, 32_000), 4096);
    }

    #[test]
    fn padrao_respeita_a_ram_do_pc() {
        assert_eq!(default_memory_mb(452, 12_000), 7200);
        // Nunca abaixo do que o launcher sempre usou.
        assert_eq!(default_memory_mb(452, 6_000), 4096);
    }
}
