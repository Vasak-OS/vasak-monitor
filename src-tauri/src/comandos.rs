//! Lo que el frontend puede pedir.
//!
//! Todo el trabajo pasa por acá y no por el frontend: lo que cruza el IPC son
//! números, no listas de miles de líneas para procesar en JavaScript. En un monitor
//! eso importa el doble, porque es la aplicación que muestra el consumo.

use crate::muestreo::{cpu, discos, gpu, memoria, procesos, red, ventanas};
use crate::{limpieza, proyectos, registros, servicios};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// Lo que hace falta recordar entre dos muestras.
///
/// La CPU y la red **sólo existen como diferencia**, así que sin guardar la lectura
/// anterior no hay nada que informar. Guardarlo del lado del frontend obligaría a
/// mandarle los contadores crudos y hacer la cuenta en JavaScript.
struct Anterior {
    cpu: cpu::Contadores,
    red: red::Acumulado,
    momento: Instant,
}

fn anterior() -> &'static Mutex<Option<Anterior>> {
    static A: OnceLock<Mutex<Option<Anterior>>> = OnceLock::new();
    A.get_or_init(|| Mutex::new(None))
}

/// Los jiffies de CPU de cada proceso en la muestra anterior, para poder informar
/// su uso como diferencia igual que el total.
fn jiffies_previos() -> &'static Mutex<std::collections::HashMap<u32, u64>> {
    static J: OnceLock<Mutex<std::collections::HashMap<u32, u64>>> = OnceLock::new();
    J.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Para el uso de GPU por proceso: el tiempo de motor de cada cliente DRM en la
/// muestra anterior, y cuándo se tomó, para informar el uso como diferencia
/// igual que la CPU.
#[allow(clippy::type_complexity)]
fn gpu_previo() -> &'static Mutex<(std::collections::HashMap<u64, u64>, Option<Instant>)> {
    static G: OnceLock<Mutex<(std::collections::HashMap<u64, u64>, Option<Instant>)>> =
        OnceLock::new();
    G.get_or_init(|| Mutex::new((std::collections::HashMap::new(), None)))
}

fn leer(ruta: &str) -> String {
    std::fs::read_to_string(ruta).unwrap_or_default()
}

fn leer_path(ruta: &std::path::Path) -> String {
    std::fs::read_to_string(ruta).unwrap_or_default()
}

// ── Recursos ───────────────────────────────────────────────

#[derive(serde::Serialize)]
pub struct Disco {
    pub punto: String,
    pub tipo: String,
    pub total: u64,
    pub usado: u64,
}

#[derive(serde::Serialize)]
pub struct Gpu {
    /// El controlador —`amdgpu`, `i915`— o, si no se pudo leer, el nombre de la
    /// tarjeta en `/sys/class/drm`. Es lo que distingue una tarjeta de otra.
    pub nombre: String,
    pub vram_usada: u64,
    pub vram_total: u64,
    /// `None` cuando la tarjeta no publica su nivel de uso: no es 0 %, es que no
    /// se sabe, y la vista lo dice en lugar de dibujar una GPU siempre ociosa.
    pub uso: Option<f32>,
}

#[derive(serde::Serialize)]
pub struct Recursos {
    /// `None` en la primera muestra: no hay con qué comparar, y devolver 0
    /// dibujaría una caída a cero que no ocurrió.
    pub cpu: Option<f32>,
    pub nucleos: usize,
    pub ram_usada: u64,
    pub ram_total: u64,
    pub ram_cache: u64,
    pub swap: Option<f32>,
    pub bajada: Option<f64>,
    pub subida: Option<f64>,
    pub discos: Vec<Disco>,
    /// Las tarjetas de video que exponen su uso. Vacío cuando no hay ninguna
    /// legible, y entonces la vista no muestra la sección: «no disponible» en
    /// lugar de ceros falsos.
    pub gpus: Vec<Gpu>,
}

/// Las tarjetas de video que exponen su uso por sysfs.
fn gpus() -> Vec<Gpu> {
    gpus_en(std::path::Path::new("/sys/class/drm"))
}

/// La lógica de `gpus`, con la raíz inyectable para poder probarla.
///
/// Se recorre `raiz` —en el sistema, `/sys/class/drm`—, se queda con las
/// tarjetas (`card0`, `card1`) y no con los conectores (`card1-DP-1`) ni los
/// nodos de render (`renderD128`), y se lee la memoria de cada una. Una máquina
/// sin GPU legible devuelve la lista vacía; no es un error, es el caso de «no
/// disponible».
fn gpus_en(raiz: &std::path::Path) -> Vec<Gpu> {
    let Ok(entradas) = std::fs::read_dir(raiz) else {
        return Vec::new();
    };

    let mut lista: Vec<Gpu> = Vec::new();
    for entrada in entradas.flatten() {
        let nombre = entrada.file_name().to_string_lossy().into_owned();
        if !gpu::es_tarjeta(&nombre) {
            continue;
        }
        let dir = entrada.path().join("device");
        let Some(t) = gpu::tarjeta_de(
            &leer_path(&dir.join("mem_info_vram_total")),
            &leer_path(&dir.join("mem_info_vram_used")),
            &leer_path(&dir.join("gpu_busy_percent")),
            &leer_path(&dir.join("uevent")),
        ) else {
            continue;
        };
        lista.push(Gpu {
            nombre: if t.driver.is_empty() {
                nombre
            } else {
                // El controlador y la tarjeta: dos GPU del mismo controlador
                // —dos «amdgpu»— quedan con nombres distintos, que si no la vista
                // titularía las dos igual y no se sabría cuál es cuál.
                format!("{} ({nombre})", t.driver)
            },
            vram_usada: t.vram_usada,
            vram_total: t.vram_total,
            uso: t.uso,
        });
    }

    // Orden estable por nombre: así la vista no reordena las tarjetas entre
    // muestras, que haría saltar las series de cada gráfico.
    lista.sort_by(|a, b| a.nombre.cmp(&b.nombre));
    lista
}

// ── Competencia por la VRAM (uso de GPU por proceso) ───────────────────────

#[derive(serde::Serialize)]
pub struct GpuProceso {
    pub pid: u32,
    pub nombre: String,
    pub vram: u64,
    /// `None` hasta tener dos muestras del proceso: el uso es una diferencia.
    pub uso: Option<f32>,
}

/// Los procesos que compiten por la VRAM, de mayor a menor, al estilo «Flow».
///
/// Lee los `fdinfo` de DRM de `/proc`. Sin privilegios sólo se ven los procesos
/// propios —el caso normal en el escritorio de una persona—; los ajenos no se
/// leen y no aparecen, que es degradar y no romper (decisión 2). Devuelve a lo
/// sumo los primeros, que son los que importan en una competencia por memoria.
#[tauri::command]
pub fn competencia_gpu() -> Vec<GpuProceso> {
    let muestras = clientes_drm(std::path::Path::new("/proc"));
    let ahora = Instant::now();

    let procesos = {
        let mut guardia = gpu_previo().lock().unwrap_or_else(|e| e.into_inner());
        let transcurrido = guardia
            .1
            .map(|m| ahora.saturating_duration_since(m).as_nanos() as u64)
            .unwrap_or(0);
        let (procesos, nuevo) = gpu::agregar_procesos(muestras, &guardia.0, transcurrido);
        *guardia = (nuevo, Some(ahora));
        procesos
    };

    // Las NVIDIA con el controlador propietario no aparecen por los `fdinfo` de
    // DRM; se le piden aparte a `nvidia-smi` y se fusionan por pid antes de rankear.
    let procesos = gpu::fusionar_nvidia(procesos, procesos_nvidia());

    procesos
        .into_iter()
        // La competencia es por VRAM: un proceso que abrió la GPU pero no tiene
        // memoria residente no compite por nada y sólo alargaría la lista.
        .filter(|p| p.vram > 0)
        .take(12)
        .map(|p| GpuProceso {
            pid: p.pid,
            nombre: p.nombre,
            vram: p.vram,
            uso: p.uso,
        })
        .collect()
}

/// Recorre `/proc` y junta los clientes DRM de cada proceso: un elemento por fd
/// de DRM legible, con el pid y el nombre del proceso.
///
/// Lo que no se puede leer se saltea sin ruido: un proceso que muere a mitad de
/// la lectura, un `fdinfo` de otro usuario sin permiso. La raíz entra por
/// parámetro —en el sistema, `/proc`— para poder probar el recorrido sobre un
/// árbol de mentira.
fn clientes_drm(proc: &std::path::Path) -> Vec<(u32, String, gpu::ClienteDrm)> {
    let Ok(entradas) = std::fs::read_dir(proc) else {
        return Vec::new();
    };

    let mut salida = Vec::new();
    for entrada in entradas.flatten() {
        let Ok(pid) = entrada.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let dir = entrada.path();
        let Ok(fds) = std::fs::read_dir(dir.join("fdinfo")) else {
            continue;
        };
        let mut clientes = Vec::new();
        for fd in fds.flatten() {
            let Ok(texto) = std::fs::read_to_string(fd.path()) else {
                continue;
            };
            if let Some(c) = gpu::cliente_de_fdinfo(&texto) {
                clientes.push(c);
            }
        }
        if clientes.is_empty() {
            continue;
        }
        let nombre = nombre_de_proceso(&dir);
        for c in clientes {
            salida.push((pid, nombre.clone(), c));
        }
    }
    salida
}

/// Los procesos que NVIDIA informa que ocupan VRAM, con su nombre resuelto desde
/// `/proc` igual que el resto de las vistas.
///
/// El controlador propietario de NVIDIA no publica la VRAM por proceso en los
/// `fdinfo` de DRM, así que se la pide a `nvidia-smi`. Es opcional en tiempo de
/// ejecución: si el módulo `nvidia` no está cargado —la mayoría de los equipos,
/// AMD o Intel— no se intenta siquiera, y no se gasta un subproceso por muestra;
/// si está cargado pero `nvidia-smi` no está instalado o falla, se devuelve vacío
/// y la vista sigue con el camino DRM, sin romper (decisión 2). No es una
/// dependencia dura: se detecta y se degrada.
fn procesos_nvidia() -> Vec<(u32, String, u64)> {
    procesos_nvidia_desde(
        std::path::Path::new("/sys/module/nvidia"),
        std::path::Path::new("/proc"),
        salida_nvidia_smi,
    )
}

/// La lógica de [`procesos_nvidia`], con las rutas del módulo y de `/proc`, y la
/// fuente del CSV, inyectables para poder probarla sin hardware NVIDIA: con un
/// `modulo` que no existe se verifica que el camino se apaga y devuelve vacío sin
/// pedir el CSV (decisión 2), y con una `fuente` de mentira se prueba la fusión
/// completa. En producción la `fuente` es [`salida_nvidia_smi`], que corre el
/// programa de verdad.
fn procesos_nvidia_desde(
    modulo: &std::path::Path,
    proc: &std::path::Path,
    fuente: impl FnOnce() -> Option<String>,
) -> Vec<(u32, String, u64)> {
    // El módulo del controlador propietario no está cargado: la mayoría de los
    // equipos (AMD/Intel). Así no se gasta un subproceso por muestra en ellos.
    if !modulo.exists() {
        return Vec::new();
    }
    let Some(csv) = fuente() else {
        return Vec::new();
    };
    resolver_nvidia(&csv, proc)
}

/// Cuánto se espera a `nvidia-smi` antes de darlo por colgado. `competencia_gpu`
/// corre en cada muestra y el frontend la espera antes de agendar la siguiente
/// (`useSondeo`), así que un `nvidia-smi` trabado —un controlador en mal estado—
/// congelaría el sondeo entero. Dos segundos es de sobra para listar procesos.
const LIMITE_NVIDIA_SMI: std::time::Duration = std::time::Duration::from_secs(2);

/// Corre `nvidia-smi` y devuelve su salida, o `None` si el programa no está, no
/// tiene permiso, falla o se cuelga: nada que fusionar, y la vista sigue con el
/// camino DRM. Lanza el proceso y delega la espera acotada en [`salida_con_limite`].
fn salida_nvidia_smi() -> Option<String> {
    let hijo = std::process::Command::new("nvidia-smi")
        .args([
            "--query-compute-apps=pid,used_memory",
            "--format=csv,noheader,nounits",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    salida_con_limite(hijo, LIMITE_NVIDIA_SMI)
}

/// Espera a que un subproceso termine, con un tope de tiempo: si se pasa, lo mata
/// y lo cosecha y devuelve `None`, para que un programa colgado no deje esperando
/// a quien llama. Devuelve su `stdout` sólo si terminó bien.
///
/// Toma el hijo ya lanzado para poder probar el tope con subprocesos cualquiera
/// (`sleep`, `printf`, `false`), sin depender de `nvidia-smi` ni de hardware. La
/// salida de `nvidia-smi` es chica (unas líneas), muy por debajo del buffer de la
/// tubería, así que leerla después de que el proceso terminó no se traba.
fn salida_con_limite(mut hijo: std::process::Child, limite: std::time::Duration) -> Option<String> {
    use std::io::Read;
    let inicio = Instant::now();
    loop {
        match hijo.try_wait() {
            Ok(Some(estado)) => {
                if !estado.success() {
                    return None;
                }
                let mut buffer = String::new();
                hijo.stdout.take()?.read_to_string(&mut buffer).ok()?;
                return Some(buffer);
            }
            Ok(None) => {
                if inicio.elapsed() >= limite {
                    let _ = hijo.kill();
                    let _ = hijo.wait();
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            Err(_) => return None,
        }
    }
}

/// Arma los procesos de NVIDIA a partir de la salida de `nvidia-smi`, resolviendo
/// el nombre de cada pid desde `proc`.
///
/// Separada de la llamada al programa —y con la raíz de `/proc` inyectable— para
/// probar el parseo y la resolución de nombres sobre un árbol de mentira, sin
/// hardware NVIDIA. El parseo de la salida vive en [`gpu::procesos_nvidia_de`].
fn resolver_nvidia(csv: &str, proc: &std::path::Path) -> Vec<(u32, String, u64)> {
    gpu::procesos_nvidia_de(csv)
        .into_iter()
        .map(|p| {
            let nombre = nombre_de_proceso(&proc.join(p.pid.to_string()));
            (p.pid, nombre, p.vram)
        })
        .collect()
}

/// El nombre de un proceso: la primera palabra de su `cmdline`, o el `comm` si no
/// la hay. El mismo criterio que la lista de aplicaciones, para que un mismo
/// programa se llame igual en las dos vistas.
fn nombre_de_proceso(dir: &std::path::Path) -> String {
    let cmdline = std::fs::read(dir.join("cmdline")).unwrap_or_default();
    if let Some(nombre) = procesos::nombre_de_cmdline(&cmdline) {
        return nombre;
    }
    leer_path(&dir.join("comm")).trim().to_string()
}

/// El espacio de un sistema de archivos, con `statvfs`.
fn espacio_de(punto: &str) -> Option<(u64, u64)> {
    let ruta = std::ffi::CString::new(punto).ok()?;
    let mut datos: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(ruta.as_ptr(), &mut datos) } != 0 {
        return None;
    }
    let bloque = datos.f_frsize as u64;
    let total = datos.f_blocks as u64 * bloque;
    // `f_bavail` y no `f_bfree`: el segundo incluye los bloques reservados para
    // root, que no están disponibles para la persona. Usarlo informa más espacio
    // libre del que se puede usar.
    let libre = datos.f_bavail as u64 * bloque;
    Some((total, total.saturating_sub(libre)))
}

#[tauri::command]
pub fn recursos() -> Recursos {
    let stat = leer("/proc/stat");
    let contadores = cpu::contadores_de(&stat).unwrap_or_default();
    let acumulado = red::acumulado_de(&leer("/proc/net/dev"));
    let ahora = Instant::now();

    let (uso_cpu, caudal) = {
        let mut guardia = anterior().lock().unwrap_or_else(|e| e.into_inner());
        let previo = guardia.as_ref();
        let uso = previo.and_then(|p| contadores.uso_desde(p.cpu));
        let caudal = previo.and_then(|p| acumulado.caudal_desde(p.red, ahora - p.momento));
        *guardia = Some(Anterior {
            cpu: contadores,
            red: acumulado,
            momento: ahora,
        });
        (uso, caudal)
    };

    let m = memoria::memoria_de(&leer("/proc/meminfo"));

    let discos = discos::montajes_de(&leer("/proc/mounts"))
        .into_iter()
        .filter_map(|mo| {
            let (total, usado) = espacio_de(&mo.punto)?;
            // Un sistema de archivos de cero bytes no es un disco: pasa con
            // montajes especiales que se colaron, y mostrarlo da una división por
            // cero en la barra.
            if total == 0 {
                return None;
            }
            Some(Disco {
                punto: mo.punto,
                tipo: mo.tipo,
                total,
                usado,
            })
        })
        .collect();

    Recursos {
        cpu: uso_cpu,
        nucleos: cpu::nucleos_en(&stat),
        ram_usada: m.en_uso_kib() * 1024,
        ram_total: m.total_kib * 1024,
        ram_cache: m.cache_kib * 1024,
        swap: m.uso_de_swap(),
        bajada: caudal.map(|c| c.bajada),
        subida: caudal.map(|c| c.subida),
        discos,
        gpus: gpus(),
    }
}

// ── Aplicaciones ───────────────────────────────────────────

#[derive(serde::Serialize)]
pub struct Aplicacion {
    pub pid: u32,
    pub nombre: String,
    pub memoria: u64,
    /// `None` en la primera muestra, por lo mismo que la CPU total.
    pub cpu: Option<f32>,
    /// Si tiene una conexión gráfica abierta con el compositor.
    ///
    /// Es lo que separa lo que la persona abrió de lo que corre por su cuenta. Ver
    /// `muestreo::ventanas` para qué mide exactamente y qué no.
    pub con_ventana: bool,
}

#[tauri::command]
pub fn aplicaciones() -> Vec<Aplicacion> {
    let pagina = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
    let mut lista: Vec<procesos::Proceso> = Vec::new();

    let Ok(entradas) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };

    for entrada in entradas.flatten() {
        let Ok(pid) = entrada.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        // El proceso puede morir entre listar /proc y leer su stat; se saltea.
        let Ok(stat) = std::fs::read_to_string(entrada.path().join("stat")) else {
            continue;
        };
        let Some(mut p) = procesos::proceso_de(pid, &stat) else {
            continue;
        };
        let cmdline = std::fs::read(entrada.path().join("cmdline")).unwrap_or_default();
        let vacia = cmdline.iter().all(|b| *b == 0);
        if procesos::es_del_kernel(&p.nombre, vacia) {
            continue;
        }
        if let Some(nombre) = procesos::nombre_de_cmdline(&cmdline) {
            p.nombre = nombre;
        }
        lista.push(p);
    }

    // Quién habla con el compositor. Se pregunta una vez por muestra y no por
    // proceso: son 200 procesos y una sola pasada de `ss`.
    let con_ventana = ventanas::detectar();

    // La marca se propaga al grupo: si **cualquiera** de los procesos de una
    // aplicación tiene ventana, la aplicación la tiene. Un navegador abre la
    // ventana en un proceso y decodifica en otros, y mirando sólo el pid que queda
    // como representante del grupo la mitad de las aplicaciones se clasificarían
    // mal según qué proceso arrancó primero.
    let grupos_con_ventana: std::collections::HashSet<String> = lista
        .iter()
        .filter(|p| con_ventana.contains(&p.pid))
        .map(|p| p.nombre.clone())
        .collect();

    let agrupados = procesos::agrupar(lista);

    // El uso de CPU de cada aplicación, como diferencia con la muestra anterior.
    let mut previos = jiffies_previos().lock().unwrap_or_else(|e| e.into_inner());
    let mut salida: Vec<Aplicacion> = agrupados
        .iter()
        .map(|p| {
            let cpu = previos.get(&p.pid).and_then(|antes| {
                let delta = p.jiffies.checked_sub(*antes)?;
                // Sin el total de jiffies transcurridos no se puede sacar un
                // porcentaje comparable; se informa el delta relativo al reloj.
                Some(delta as f32)
            });
            Aplicacion {
                pid: p.pid,
                nombre: p.nombre.clone(),
                memoria: p.paginas * pagina,
                cpu,
                con_ventana: grupos_con_ventana.contains(&p.nombre),
            }
        })
        .collect();

    *previos = agrupados.iter().map(|p| (p.pid, p.jiffies)).collect();

    // De mayor a menor memoria: es el orden en que alguien busca qué está pesando.
    salida.sort_by_key(|a| std::cmp::Reverse(a.memoria));
    salida
}

/// Cierra una aplicación, pidiéndole primero que se cierre sola.
///
/// `SIGTERM` y no `SIGKILL`: lo primero le da al programa la chance de guardar lo
/// que tenga abierto. Un monitor que mata sin avisar pierde trabajo de la persona,
/// y eso no se puede deshacer.
#[tauri::command]
pub fn cerrar(pid: u32) -> Result<(), String> {
    // Al grupo y no al proceso: un navegador son diez procesos y matar sólo el
    // padre deja los hijos huérfanos consumiendo lo mismo.
    let resultado = unsafe { libc::kill(-(pid as i32), libc::SIGTERM) };
    if resultado == 0 {
        return Ok(());
    }
    // Sin grupo propio, al proceso solo.
    if unsafe { libc::kill(pid as i32, libc::SIGTERM) } == 0 {
        Ok(())
    } else {
        Err(format!("no se pudo cerrar el proceso {pid}"))
    }
}

// ── Servicios ──────────────────────────────────────────────

#[tauri::command]
pub fn lista_de_servicios() -> Vec<servicios::Servicio> {
    let mut todos = Vec::new();

    for (del_usuario, ambito) in [(true, "--user"), (false, "--system")] {
        let salida = std::process::Command::new("systemctl")
            .args([
                ambito,
                "list-units",
                "--type=service",
                "--plain",
                "--no-legend",
                "--all",
            ])
            .output();
        if let Ok(s) = salida {
            todos.extend(servicios::servicios_de(
                &String::from_utf8_lossy(&s.stdout),
                del_usuario,
            ));
        }
    }

    servicios::ordenar(todos)
}

/// Arranca, para o reinicia un servicio.
///
/// Los del usuario van directo; los del sistema por `pkexec`, que lo pregunta con
/// el agente de polkit que ya está corriendo. Hacerlo al revés —intentar sin
/// privilegios y fallar— daría un error en lugar de una pregunta.
#[tauri::command]
pub fn accion_de_servicio(unidad: String, accion: String, del_usuario: bool) -> Result<(), String> {
    if !matches!(accion.as_str(), "start" | "stop" | "restart") {
        return Err(format!("acción desconocida: {accion}"));
    }

    let salida = if del_usuario {
        std::process::Command::new("systemctl")
            .args(["--user", &accion, &unidad])
            .output()
    } else {
        std::process::Command::new("pkexec")
            .args(["systemctl", &accion, &unidad])
            .output()
    };

    match salida {
        Ok(s) if s.status.success() => Ok(()),
        Ok(s) => {
            let motivo = String::from_utf8_lossy(&s.stderr).trim().to_string();
            Err(if motivo.is_empty() {
                format!("{accion} sobre {unidad} falló")
            } else {
                motivo
            })
        }
        Err(e) => Err(format!("no se pudo ejecutar systemctl: {e}")),
    }
}

// ── Limpieza ───────────────────────────────────────────────

#[derive(serde::Serialize)]
pub struct Recuperable {
    pub tarea: limpieza::Tarea,
    /// Bytes, o `None` para las tareas de memoria, que no liberan disco.
    pub bytes: Option<u64>,
    pub necesita_autenticar: bool,
}

fn du_de(ruta: &std::path::Path) -> Option<u64> {
    let salida = std::process::Command::new("du")
        .arg("-sb")
        .arg(ruta)
        .output()
        .ok()?;
    limpieza::bytes_de_du(&String::from_utf8_lossy(&salida.stdout))
}

#[tauri::command]
pub fn recuperable() -> Vec<Recuperable> {
    let home = std::env::var("HOME").unwrap_or_default();
    let mut lista = Vec::new();

    for tarea in [
        limpieza::Tarea::CacheDeUsuario,
        limpieza::Tarea::Papelera,
        limpieza::Tarea::CacheDePaquetes,
        limpieza::Tarea::DiarioViejo,
        limpieza::Tarea::PaquetesHuerfanos,
        limpieza::Tarea::SwapALaMemoria,
        limpieza::Tarea::CacheDelKernel,
    ] {
        let bytes = if !tarea.recupera_disco() {
            None
        } else if let Some(ruta) = limpieza::ruta_de(tarea, &home) {
            du_de(&ruta)
        } else {
            match tarea {
                limpieza::Tarea::CacheDePaquetes => {
                    du_de(std::path::Path::new("/var/cache/pacman/pkg"))
                }
                limpieza::Tarea::DiarioViejo => std::process::Command::new("journalctl")
                    .arg("--disk-usage")
                    .output()
                    .ok()
                    .and_then(|s| limpieza::bytes_del_diario(&String::from_utf8_lossy(&s.stdout))),
                // Los huérfanos se miden en cantidad, no en bytes: cuánto ocupan
                // exige consultar cada uno, y el número que importa es cuántos son.
                limpieza::Tarea::PaquetesHuerfanos => None,
                _ => None,
            }
        };

        lista.push(Recuperable {
            tarea,
            bytes,
            necesita_autenticar: tarea.necesita_autenticar(),
        });
    }

    lista
}

/// Ejecuta varias tareas seguidas.
///
/// Devuelve qué falló en lugar de cortar en la primera: si la caché de paquetes no
/// se puede tocar, la papelera y el diario igual se limpian. Cortar dejaría el
/// trabajo a medias sin decir cuánto se hizo.
///
/// Las que piden autenticar se agrupan al final para que polkit pregunte una sola
/// vez seguida en lugar de intercalar diálogos entre tareas silenciosas.
#[tauri::command]
pub fn limpiar_todo(tareas: Vec<limpieza::Tarea>) -> Vec<String> {
    let mut ordenadas = tareas;
    ordenadas.sort_by_key(|t| t.necesita_autenticar());

    ordenadas
        .into_iter()
        .filter_map(|t| limpiar(t).err().map(|e| format!("{t:?}: {e}")))
        .collect()
}

#[tauri::command]
pub fn limpiar(tarea: limpieza::Tarea) -> Result<(), String> {
    let home = std::env::var("HOME").unwrap_or_default();

    let (programa, argumentos): (&str, Vec<String>) = match tarea {
        limpieza::Tarea::CacheDeUsuario | limpieza::Tarea::Papelera => {
            let ruta = limpieza::ruta_de(tarea, &home)
                .ok_or_else(|| "sin ruta para esa tarea".to_string())?;
            // El contenido, no la carpeta: borrar `~/.cache` entero hace que los
            // programas que la esperan fallen hasta volver a crearla.
            (
                "sh",
                vec![
                    "-c".into(),
                    format!(
                        "rm -rf -- {}/..?* {}/.[!.]* {}/*",
                        ruta.display(),
                        ruta.display(),
                        ruta.display()
                    ),
                ],
            )
        }
        limpieza::Tarea::CacheDePaquetes => ("pkexec", vec!["paccache".into(), "-rk1".into()]),
        limpieza::Tarea::DiarioViejo => (
            "pkexec",
            vec!["journalctl".into(), "--vacuum-time=7d".into()],
        ),
        limpieza::Tarea::PaquetesHuerfanos => (
            "pkexec",
            vec![
                "sh".into(),
                "-c".into(),
                // Sin huérfanos, `pacman -Rns` sin argumentos falla; el `||` deja
                // que eso cuente como éxito en lugar de mostrar un error.
                "pacman -Qtdq | pacman -Rns - --noconfirm || true".into(),
            ],
        ),
        limpieza::Tarea::SwapALaMemoria => (
            "pkexec",
            vec!["sh".into(), "-c".into(), "swapoff -a && swapon -a".into()],
        ),
        limpieza::Tarea::CacheDelKernel => (
            "pkexec",
            vec![
                "sh".into(),
                "-c".into(),
                "sync && echo 3 > /proc/sys/vm/drop_caches".into(),
            ],
        ),
    };

    let salida = std::process::Command::new(programa)
        .args(&argumentos)
        .output()
        .map_err(|e| format!("no se pudo ejecutar {programa}: {e}"))?;

    if salida.status.success() {
        Ok(())
    } else {
        let motivo = String::from_utf8_lossy(&salida.stderr).trim().to_string();
        Err(if motivo.is_empty() {
            "la limpieza no se completó".to_string()
        } else {
            motivo
        })
    }
}

// ── Registros ──────────────────────────────────────────────

/// Los orígenes del ecosistema que alguna vez escribieron en el diario.
///
/// Se pregunta con `journalctl -F <campo>`, que enumera los valores de un campo
/// usando el índice del diario. Leer las entradas y juntar los orígenes también
/// serviría, pero sólo vería las últimas N líneas: una app que escribió al
/// arrancar y se quedó callada no aparecería en el selector.
///
/// No se acota al arranque actual porque `-F` no admite `-b`; ver
/// `registros::argumentos_de_campo`.
fn origenes_presentes() -> Vec<String> {
    let mut texto = String::new();
    for (ambito, unidad) in [
        ("--user", "_SYSTEMD_USER_UNIT"),
        ("--system", "_SYSTEMD_UNIT"),
    ] {
        for campo in ["SYSLOG_IDENTIFIER", "_COMM", unidad] {
            if let Ok(s) = std::process::Command::new("journalctl")
                .args(registros::argumentos_de_campo(ambito, campo))
                .output()
            {
                texto.push_str(&String::from_utf8_lossy(&s.stdout));
                texto.push('\n');
            }
        }
    }
    registros::origenes_de(&texto)
}

/// El catálogo del selector de apps de la pantalla de registros.
#[tauri::command]
pub fn apps_del_diario() -> Vec<registros::AppDelDiario> {
    registros::catalogo(&origenes_presentes())
}

/// Las entradas del diario, filtradas por app.
///
/// `app` vacío es el ecosistema entero, `"*"` es el diario completo —VasakOS y lo
/// demás— y cualquier otro valor es una sola app. El filtro va a `journalctl` y no
/// se hace acá con los resultados: con `-n 500` sin filtrar, las líneas de una app
/// tranquila las tapan las del resto y la pantalla queda vacía aunque el diario
/// las tenga.
#[tauri::command]
pub fn registros_de_vasakos(
    solo_problemas: bool,
    cantidad: u32,
    app: Option<String>,
) -> Vec<registros::Entrada> {
    let pedidas = cantidad.clamp(20, 2000);
    // Se lee de más cuando hay que filtrar: los errores que el programa marca en
    // el texto son informativos para el diario, así que `-p err` los perdería.
    let a_leer = registros::a_leer(pedidas, solo_problemas).to_string();
    let pedido = app.unwrap_or_default();

    // Un id inválido se trata como «todo el ecosistema» en lugar de pasarse: un
    // valor que empiece con `-` sería una opción para `journalctl`.
    let coincidencias = if pedido == registros::TODO_EL_SISTEMA {
        Vec::new()
    } else if pedido != registros::TODO_EL_ECOSISTEMA && registros::id_valido(&pedido) {
        registros::coincidencias_de(&registros::nombres_de(&pedido))
    } else {
        registros::coincidencias_de(&origenes_presentes())
    };

    let mut entradas = Vec::new();
    for ambito in ["--user", "--system"] {
        // Sin `-p err`: el filtro por severidad se hace más abajo, con el nivel ya
        // corregido por lo que el propio programa escribió.
        let mut argumentos = vec![ambito, "-o", "json", "-n", &a_leer, "--no-pager", "-b"];
        // Las coincidencias van al final: `journalctl` las quiere después de las
        // opciones.
        argumentos.extend(coincidencias.iter().map(|c| c.as_str()));

        if let Ok(s) = std::process::Command::new("journalctl")
            .args(&argumentos)
            .output()
        {
            entradas.extend(registros::entradas_de(&String::from_utf8_lossy(&s.stdout)));
        }
    }

    // De lo más nuevo a lo más viejo: el problema que se busca acaba de pasar.
    entradas.sort_by_key(|e| std::cmp::Reverse(e.microsegundos));
    entradas.dedup_by(|a, b| a.microsegundos == b.microsegundos && a.mensaje == b.mensaje);

    if solo_problemas {
        entradas.retain(registros::Entrada::es_problema);
    }
    entradas.truncate(pedidas as usize);
    entradas
}

/// El desplazamiento horario, para mostrar las horas del diario en local.
#[tauri::command]
pub fn desplazamiento_horario() -> i64 {
    std::process::Command::new("date")
        .arg("+%z")
        .output()
        .ok()
        .and_then(|s| String::from_utf8(s.stdout).ok())
        .and_then(|t| desplazamiento_desde_z(t.trim()))
        .unwrap_or(0)
}

/// Convierte un `+HHMM` como el de `date +%z` en segundos.
pub fn desplazamiento_desde_z(texto: &str) -> Option<i64> {
    if texto.len() != 5 {
        return None;
    }
    let signo = match texto.as_bytes()[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let horas: i64 = texto[1..3].parse().ok()?;
    let minutos: i64 = texto[3..5].parse().ok()?;
    Some(signo * (horas * 3600 + minutos * 60))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el_desplazamiento_de_zona_se_lee_bien() {
        assert_eq!(desplazamiento_desde_z("+0000"), Some(0));
        assert_eq!(desplazamiento_desde_z("-0300"), Some(-10_800));
        assert_eq!(desplazamiento_desde_z("+0530"), Some(19_800));
        // Lo que no tiene esa forma no se toma por cero: un desplazamiento
        // inventado corre todas las horas del diario.
        assert_eq!(desplazamiento_desde_z(""), None);
        assert_eq!(desplazamiento_desde_z("0300"), None);
        assert_eq!(desplazamiento_desde_z("+03:00"), None);
    }

    #[test]
    fn solo_se_aceptan_las_tres_acciones_de_servicio() {
        // Sin esto, el nombre de la acción llega tal cual a `systemctl` y cualquier
        // cadena se convierte en un subcomando: «mask», «disable», o algo peor con
        // pkexec por delante.
        let error = accion_de_servicio("x.service".into(), "mask".into(), true);
        assert!(error.is_err());
        let error = accion_de_servicio("x.service".into(), "; rm -rf /".into(), true);
        assert!(error.is_err());
    }
}

// ── Carpetas de proyectos de desarrollo ────────────────────────────────

/// Si una carpeta cae dentro de un repositorio git, y si ese repositorio la ignora.
///
/// Una sola llamada contesta las dos cosas. `check-ignore` sale con 0 si la ruta
/// está ignorada, 1 si no, y 128 si no hay repositorio — que es justo la
/// distinción que hace falta y por eso se mira el código y no la salida.
fn estado_en_git(ruta: &std::path::Path) -> (bool, bool) {
    let Some(padre) = ruta.parent() else {
        return (false, false);
    };
    let salida = std::process::Command::new("git")
        .args(["-C", &padre.to_string_lossy(), "check-ignore", "-q", "--"])
        .arg(ruta)
        .output();

    match salida {
        Ok(s) => match s.status.code() {
            Some(0) => (true, true),  // hay repo y la ignora
            Some(1) => (true, false), // hay repo y NO la ignora
            _ => (false, false),      // 128: no hay repositorio
        },
        // Sin git instalado no se puede comprobar nada, así que se responde «no
        // hay repo»: las inequívocas siguen ofreciéndose y el resto no.
        Err(_) => (false, false),
    }
}

/// Busca carpetas de dependencias y compilación que se puedan borrar.
///
/// Devuelve la lista **sin medir**. Medir es lo lento —un `du` sobre un `target`
/// de 40 GB tarda— y la lista sirve desde el primer momento sin los tamaños; los
/// pide después `medir_proyecto`, de a uno, así la interfaz los va completando en
/// lugar de quedarse en blanco hasta que estén todos.
/// Busca las carpetas, **fuera del hilo de la interfaz**.
///
/// El recorrido de `$HOME`, los `git check-ignore` y los `du` son todos
/// bloqueantes. Un comando sincrónico de Tauri corre en el hilo principal, así que
/// tal como estaba esto congelaba la ventana durante todo el escaneo —y un `du`
/// sobre un `target` de 40 GB no se mide en milisegundos—. Peor todavía: el
/// frontend pide los tamaños de a uno para irlos mostrando, y con el hilo tomado
/// no podía dibujar ninguno hasta el final.
///
/// `spawn_blocking` y no sólo `async`: marcar la función como asíncrona sin mover
/// el trabajo deja el bloqueo en el ejecutor, que es el mismo problema con otro
/// nombre.
#[tauri::command]
pub async fn proyectos_limpiables() -> Vec<proyectos::Hallazgo> {
    tauri::async_runtime::spawn_blocking(buscar_proyectos)
        .await
        .unwrap_or_default()
}

fn buscar_proyectos() -> Vec<proyectos::Hallazgo> {
    let Some(home) = home_real() else {
        return Vec::new();
    };

    // Seis niveles desde $HOME: `~/dev/organizacion/repo/paquete/` ya son cuatro.
    const PROFUNDIDAD: usize = 6;

    let mut hallazgos: Vec<proyectos::Hallazgo> = proyectos::candidatas(&home, PROFUNDIDAD)
        .into_iter()
        .filter(|(ruta, patron)| {
            let (en_repo, ignorada) = estado_en_git(ruta);
            proyectos::se_puede_ofrecer(patron, en_repo, ignorada)
        })
        .map(|(ruta, patron)| proyectos::Hallazgo {
            proyecto: proyectos::proyecto_de(&ruta),
            clase: patron.clase,
            ruta,
            bytes: None,
        })
        .collect();

    hallazgos.sort_by(|a, b| a.ruta.cmp(&b.ruta));
    hallazgos
}

/// El tamaño de una de las carpetas encontradas.
///
/// Se comprueba que sea una candidata antes de medirla. No es por el `du` —medir
/// no rompe nada— sino porque este comando y `borrar_proyecto` comparten la
/// validación, y tenerla en un solo lugar es lo que impide que se separen.
#[tauri::command]
pub async fn medir_proyecto(ruta: String) -> Option<u64> {
    tauri::async_runtime::spawn_blocking(move || {
        let ruta = validar_candidata(&ruta).ok()?;
        du_de(&ruta)
    })
    .await
    .unwrap_or(None)
}

/// Comprueba que una ruta sea de verdad una candidata a borrar.
///
/// **Esto es lo que impide que el frontend pida borrar cualquier cosa.** El
/// comando recibe un texto, y un texto puede ser `/home/pato/Documentos`. Así que
/// no se confía: se vuelve a verificar todo desde cero —que esté bajo `$HOME`, que
/// el nombre sea un patrón, que tenga su marca hermana y que git la ignore— en
/// lugar de creerle a la lista que se mandó antes.
/// El directorio del usuario, **resuelto**.
///
/// Canonicalizado y no el texto de `$HOME` a secas: si algún componente es un
/// enlace —`/home/pato` → `/mnt/datos/pato`, que en una máquina con el home en
/// otro disco es lo normal— la ruta canonicalizada de la candidata empieza con
/// `/mnt/datos/pato` y el `$HOME` crudo dice `/home/pato`. La comparación falla,
/// y falla **hacia el lado seguro**: no se borra nada de más, pero la función
/// entera deja de servir —la lista aparece, todos los tamaños quedan en «…» y
/// cada borrado responde «esa carpeta no está en el directorio del usuario»—.
fn home_real() -> Option<std::path::PathBuf> {
    std::env::var("HOME")
        .ok()?
        .parse::<std::path::PathBuf>()
        .ok()?
        .canonicalize()
        .ok()
}

fn validar_candidata(texto: &str) -> Result<std::path::PathBuf, String> {
    let home = home_real().ok_or_else(|| "no se pudo resolver el HOME".to_string())?;
    validar_bajo(texto, &home.to_string_lossy())
}

/// La validación con el directorio del usuario explícito.
///
/// Separada de `validar_candidata` para poder probarla: el `$HOME` del proceso es
/// global y cambiarlo en un test afectaría a los que corren en paralelo.
fn validar_bajo(texto: &str, home: &str) -> Result<std::path::PathBuf, String> {
    // El home también se canonicaliza acá: quien llama puede pasar un texto con
    // enlaces —los tests pasan `temp_dir()`, que en varios sistemas es uno— y
    // comparar una ruta resuelta contra una que no lo está no funciona.
    let home = std::path::PathBuf::from(home)
        .canonicalize()
        .map_err(|e| format!("no se pudo resolver el HOME: {e}"))?;
    let ruta = std::path::PathBuf::from(texto);

    // Canonicalizada: sin esto, `$HOME/../../etc` pasaría el prefijo.
    let real = ruta
        .canonicalize()
        .map_err(|e| format!("no se pudo resolver {texto}: {e}"))?;
    if !real.starts_with(&home) {
        return Err("esa carpeta no está en el directorio del usuario".to_string());
    }

    // La misma regla estructural que aplica el escaneo: lo que está suelto en el
    // home es la configuración de una herramienta, no un proyecto. Acá se repite
    // porque este comando no le cree a la lista.
    if proyectos::es_hijo_directo(&real, &home) {
        return Err("esa carpeta es del directorio del usuario, no de un proyecto".to_string());
    }

    let nombre = real
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let patron = proyectos::patron_de(&nombre)
        .ok_or_else(|| format!("«{nombre}» no es una carpeta de proyecto"))?;

    if !proyectos::tiene_la_marca(&real, patron) {
        return Err(format!(
            "no hay ninguno de {:?} al lado: no parece un proyecto",
            patron.marcas
        ));
    }

    let (en_repo, ignorada) = estado_en_git(&real);
    if !proyectos::se_puede_ofrecer(patron, en_repo, ignorada) {
        return Err("esa carpeta está versionada o su nombre no es concluyente".to_string());
    }

    Ok(real)
}

/// Borra una de las carpetas encontradas.
///
/// Sin `pkexec`: todo esto vive en el directorio del usuario y no hace falta
/// autenticar. Pedir contraseña para borrar un `node_modules` propio sería teatro.
#[tauri::command]
pub async fn borrar_proyecto(ruta: String) -> Result<u64, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let real = validar_candidata(&ruta)?;
        // Se mide antes de borrar: después no hay nada que medir, y el número es
        // lo que la interfaz muestra como recuperado.
        let bytes = du_de(&real).unwrap_or(0);
        std::fs::remove_dir_all(&real)
            .map_err(|e| format!("no se pudo borrar {}: {e}", real.display()))?;
        Ok(bytes)
    })
    .await
    .map_err(|e| format!("el borrado no terminó: {e}"))?
}

#[cfg(test)]
mod tests_proyectos {
    use super::*;

    /// Un árbol con un proyecto de verdad y cosas que no hay que tocar.
    ///
    /// El nombre entra por parámetro y no es cosmético: los tests corren en
    /// paralelo, y con un único directorio compartido cada uno borraba el árbol
    /// del otro a mitad de camino. Pasaban de a uno y fallaban en conjunto, que
    /// es la forma más molesta de test roto.
    fn arbol(nombre: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("vsk-val-{nombre}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("app/node_modules")).expect("crear");
        std::fs::write(dir.join("app/package.json"), b"{}").expect("marca");
        // Un `target` sin Cargo.toml al lado: se parece y no lo es.
        std::fs::create_dir_all(dir.join("disenio/target")).expect("crear");
        // Y una carpeta de datos, que no es candidata de ninguna forma.
        std::fs::create_dir_all(dir.join("Documentos")).expect("crear");
        dir
    }

    #[test]
    fn una_candidata_de_verdad_pasa() {
        let raiz = arbol("ok");
        let home = raiz.to_string_lossy().into_owned();
        let ruta = raiz.join("app/node_modules");
        assert!(
            validar_bajo(&ruta.to_string_lossy(), &home).is_ok(),
            "se rechazó un node_modules legítimo"
        );
        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[test]
    fn no_se_puede_borrar_fuera_del_home() {
        // El comando recibe un texto, y un texto puede ser cualquier cosa. Esto
        // es lo que separa «recuperar espacio» de «borrar el sistema».
        let raiz = arbol("fuera");
        let home = raiz.to_string_lossy().into_owned();
        assert!(validar_bajo("/etc", &home).is_err());
        assert!(validar_bajo("/", &home).is_err());
        // Y con un `..` que se escapa, que es el intento que un prefijo ingenuo
        // no atrapa: por eso la ruta se canonicaliza antes de comparar.
        let escape = format!("{home}/app/../../../../etc");
        assert!(
            validar_bajo(&escape, &home).is_err(),
            "un .. se escapó del home"
        );
        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[test]
    fn una_carpeta_de_datos_no_es_candidata() {
        let raiz = arbol("datos");
        let home = raiz.to_string_lossy().into_owned();
        let docs = raiz.join("Documentos");
        assert!(
            validar_bajo(&docs.to_string_lossy(), &home).is_err(),
            "se aceptó una carpeta de datos"
        );
        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[test]
    fn sin_la_marca_hermana_se_rechaza() {
        // `target` sin Cargo.toml al lado. La lista no lo ofrecería, pero el
        // comando no le cree a la lista: vuelve a comprobarlo.
        let raiz = arbol("marca");
        let home = raiz.to_string_lossy().into_owned();
        let falso = raiz.join("disenio/target");
        assert!(validar_bajo(&falso.to_string_lossy(), &home).is_err());
        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[test]
    fn un_home_con_enlaces_igual_funciona() {
        // Si algún componente del home es un enlace —`/home/pato` →
        // `/mnt/datos/pato`, normal cuando el home está en otro disco— la ruta
        // canonicalizada de la candidata no empieza con el texto crudo de $HOME.
        // El fallo va hacia el lado seguro, pero rompe la función entera: la lista
        // aparece, los tamaños quedan en «…» y cada borrado dice que la carpeta no
        // está en el home.
        let raiz = arbol("enlace");
        let alias = std::env::temp_dir().join(format!("vsk-alias-{}", std::process::id()));
        let _ = std::fs::remove_file(&alias);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&raiz, &alias).expect("enlace");

        // El home entra por el alias, la candidata por la ruta real.
        let ruta = raiz.join("app/node_modules");
        assert!(
            validar_bajo(&ruta.to_string_lossy(), &alias.to_string_lossy()).is_ok(),
            "un home con enlaces rompió la validación"
        );

        let _ = std::fs::remove_file(&alias);
        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[test]
    fn una_hija_directa_del_home_se_rechaza() {
        // La misma regla que aplica el escaneo, repetida acá porque este comando
        // no le cree a la lista. `$HOME/.gradle` es el home de Gradle.
        let raiz = arbol("hijadirecta");
        let home = raiz.to_string_lossy().into_owned();
        let gradle = raiz.join(".gradle");
        std::fs::create_dir_all(&gradle).expect("crear");

        assert!(
            validar_bajo(&gradle.to_string_lossy(), &home).is_err(),
            "se aceptó una hija directa del home"
        );
        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[test]
    fn una_ruta_que_no_existe_se_rechaza() {
        let raiz = arbol("inexistente");
        let home = raiz.to_string_lossy().into_owned();
        let inventada = raiz.join("no/existe/node_modules");
        assert!(validar_bajo(&inventada.to_string_lossy(), &home).is_err());
        let _ = std::fs::remove_dir_all(&raiz);
    }
}

#[cfg(test)]
mod tests_gpus {
    use super::*;

    /// Una raíz de mentira con nombre único por prueba y por proceso: las
    /// pruebas corren en paralelo y no deben pisarse el árbol.
    fn raiz(nombre: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("vsk-gpu-{nombre}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("crear");
        dir
    }

    /// Una tarjeta con los archivos que se pasen; `None` es un archivo ausente.
    fn tarjeta(
        raiz: &std::path::Path,
        nombre: &str,
        total: Option<&str>,
        usada: Option<&str>,
        busy: Option<&str>,
        uevent: Option<&str>,
    ) {
        let dev = raiz.join(nombre).join("device");
        std::fs::create_dir_all(&dev).expect("crear device");
        for (archivo, valor) in [
            ("mem_info_vram_total", total),
            ("mem_info_vram_used", usada),
            ("gpu_busy_percent", busy),
            ("uevent", uevent),
        ] {
            if let Some(v) = valor {
                std::fs::write(dev.join(archivo), v).expect("escribir");
            }
        }
    }

    fn amd(raiz: &std::path::Path, nombre: &str) {
        tarjeta(
            raiz,
            nombre,
            Some("2147483648\n"),
            Some("1862414336\n"),
            Some("13\n"),
            Some("DRIVER=amdgpu\n"),
        );
    }

    #[test]
    fn una_tarjeta_amdgpu_se_lee_de_sysfs() {
        let r = raiz("una");
        amd(&r, "card0");
        let gpus = gpus_en(&r);
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].nombre, "amdgpu (card0)");
        assert_eq!(gpus[0].vram_total, 2_147_483_648);
        assert_eq!(gpus[0].vram_usada, 1_862_414_336);
        assert_eq!(gpus[0].uso, Some(13.0));
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn los_conectores_y_el_nodo_de_render_no_son_tarjetas() {
        let r = raiz("conectores");
        amd(&r, "card0");
        amd(&r, "card0-DP-1");
        amd(&r, "renderD128");
        std::fs::create_dir_all(r.join("card1-HDMI-A-1")).expect("crear");
        let gpus = gpus_en(&r);
        assert_eq!(gpus.len(), 1);
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn las_tarjetas_salen_ordenadas_por_nombre() {
        let r = raiz("orden");
        // card0 sin driver se llama «card0»; card1 es «amdgpu (card1)». Por
        // nombre, «amdgpu (card1)» va antes, aunque sea la segunda tarjeta.
        tarjeta(&r, "card0", Some("1000"), Some("10"), None, Some("PCI=1\n"));
        amd(&r, "card1");
        let nombres: Vec<String> = gpus_en(&r).into_iter().map(|g| g.nombre).collect();
        assert_eq!(nombres, vec!["amdgpu (card1)", "card0"]);

        // El orden de `read_dir` lo decide el sistema de archivos: con varias
        // tarjetas de nombres desordenados, sólo el orden explícito lo fija.
        let r2 = raiz("orden-varias");
        for (i, driver) in ["zeta", "alfa", "mu", "beta", "omega", "delta"]
            .iter()
            .enumerate()
        {
            tarjeta(
                &r2,
                &format!("card{i}"),
                Some("1000"),
                Some("10"),
                None,
                Some(&format!("DRIVER={driver}\n")),
            );
        }
        let nombres: Vec<String> = gpus_en(&r2).into_iter().map(|g| g.nombre).collect();
        assert_eq!(
            nombres,
            vec![
                "alfa (card1)",
                "beta (card3)",
                "delta (card5)",
                "mu (card2)",
                "omega (card4)",
                "zeta (card0)"
            ]
        );
        let _ = std::fs::remove_dir_all(&r2);
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn una_raiz_inexistente_da_lista_vacia() {
        let r = raiz("inexistente");
        let _ = std::fs::remove_dir_all(&r);
        assert!(gpus_en(&r).is_empty());
    }

    #[test]
    fn una_tarjeta_sin_vram_no_esconde_a_las_demas() {
        let r = raiz("sinvram");
        tarjeta(&r, "card0", None, None, None, Some("DRIVER=i915\n"));
        tarjeta(&r, "card2", Some("0"), Some("0"), None, Some("DRIVER=x\n"));
        amd(&r, "card1");
        let gpus = gpus_en(&r);
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].nombre, "amdgpu (card1)");
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn sin_gpu_busy_percent_el_uso_queda_desconocido() {
        let r = raiz("sinbusy");
        tarjeta(
            &r,
            "card0",
            Some("1000"),
            Some("10"),
            None,
            Some("DRIVER=a\n"),
        );
        assert_eq!(gpus_en(&r)[0].uso, None);
        let _ = std::fs::remove_dir_all(&r);
    }
}

#[cfg(test)]
mod tests_clientes_drm {
    use super::*;

    fn raiz(nombre: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("vsk-drm-{nombre}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("crear");
        dir
    }

    fn fdinfo_drm(id: u64) -> String {
        format!("pos:\t0\ndrm-driver:\tamdgpu\ndrm-client-id:\t{id}\ndrm-resident-vram:\t4 KiB\n")
    }

    /// Un proceso de mentira con sus fds: `(número de fd, texto de fdinfo)`.
    fn proceso(
        raiz: &std::path::Path,
        pid: u32,
        fds: &[(u32, String)],
        cmdline: Option<&[u8]>,
        comm: Option<&str>,
    ) {
        let dir = raiz.join(pid.to_string());
        std::fs::create_dir_all(dir.join("fdinfo")).expect("crear fdinfo");
        for (fd, texto) in fds {
            std::fs::write(dir.join("fdinfo").join(fd.to_string()), texto).expect("escribir fd");
        }
        if let Some(c) = cmdline {
            std::fs::write(dir.join("cmdline"), c).expect("escribir cmdline");
        }
        if let Some(c) = comm {
            std::fs::write(dir.join("comm"), c).expect("escribir comm");
        }
    }

    #[test]
    fn junta_los_fds_de_drm_con_su_pid_y_nombre() {
        let r = raiz("junta");
        proceso(
            &r,
            100,
            &[(3, fdinfo_drm(7))],
            Some(b"/usr/bin/juego\0--flag\0"),
            Some("juego-comm\n"),
        );
        let v = clientes_drm(&r);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].0, 100);
        assert_eq!(v[0].1, "juego");
        assert_eq!(v[0].2.client_id, Some(7));
        assert_eq!(v[0].2.vram, 4096);
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn saltea_los_fds_que_no_son_de_drm() {
        let r = raiz("nodrm");
        proceso(
            &r,
            100,
            &[(0, "pos:\t0\nflags:\t02\n".to_string()), (4, fdinfo_drm(1))],
            Some(b"app\0"),
            None,
        );
        proceso(
            &r,
            200,
            &[(0, "pos:\t0\n".to_string())],
            Some(b"otra\0"),
            None,
        );
        let v = clientes_drm(&r);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].0, 100);
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn un_pid_sin_fdinfo_no_rompe_el_recorrido() {
        let r = raiz("sinfdinfo");
        std::fs::create_dir_all(r.join("50")).expect("crear");
        std::fs::create_dir_all(r.join("self")).expect("crear");
        std::fs::write(r.join("version"), "Linux").expect("escribir");
        proceso(&r, 100, &[(3, fdinfo_drm(1))], Some(b"app\0"), None);
        let v = clientes_drm(&r);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].0, 100);
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn sin_cmdline_el_nombre_sale_de_comm() {
        let r = raiz("comm");
        proceso(&r, 100, &[(3, fdinfo_drm(1))], None, Some("kworker-x\n"));
        let v = clientes_drm(&r);
        assert_eq!(v[0].1, "kworker-x");
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn un_cmdline_vacio_cae_a_comm() {
        let r = raiz("cmdvacio");
        proceso(
            &r,
            100,
            &[(3, fdinfo_drm(1))],
            Some(b""),
            Some("desdecomm\n"),
        );
        assert_eq!(clientes_drm(&r)[0].1, "desdecomm");
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn varios_fds_del_mismo_proceso_dan_un_elemento_cada_uno() {
        let r = raiz("varios");
        proceso(
            &r,
            100,
            &[(3, fdinfo_drm(1)), (4, fdinfo_drm(2))],
            Some(b"app\0"),
            None,
        );
        let mut ids: Vec<Option<u64>> = clientes_drm(&r).iter().map(|c| c.2.client_id).collect();
        ids.sort();
        assert_eq!(ids, vec![Some(1), Some(2)]);
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn una_raiz_inexistente_da_lista_vacia() {
        let r = raiz("noexiste").join("nada");
        assert!(clientes_drm(&r).is_empty());
    }
}

#[cfg(test)]
mod tests_resolver_nvidia {
    use super::*;

    fn raiz(nombre: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("vsk-nvd-{nombre}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("crear");
        dir
    }

    fn proceso(raiz: &std::path::Path, pid: u32, cmdline: Option<&[u8]>, comm: Option<&str>) {
        let dir = raiz.join(pid.to_string());
        std::fs::create_dir_all(&dir).expect("crear proceso");
        if let Some(c) = cmdline {
            std::fs::write(dir.join("cmdline"), c).expect("escribir cmdline");
        }
        if let Some(c) = comm {
            std::fs::write(dir.join("comm"), c).expect("escribir comm");
        }
    }

    #[test]
    fn sin_el_modulo_nvidia_cargado_no_hay_procesos_y_no_se_toca_nvidia_smi() {
        let modulo =
            std::env::temp_dir().join(format!("vsk-nvd-sin-modulo-{}-{}", std::process::id(), "x"));
        assert!(!modulo.exists());
        let r = procesos_nvidia_desde(&modulo, std::path::Path::new("/proc"), || {
            panic!("no debe pedir el CSV sin módulo")
        });
        assert!(r.is_empty());
    }

    #[test]
    fn con_el_modulo_cargado_se_consulta_la_fuente_y_se_resuelven_los_procesos() {
        let r = raiz("con-modulo-proc");
        let modulo = raiz("con-modulo");
        proceso(&r, 4242, None, Some("blender\n"));
        let s = procesos_nvidia_desde(&modulo, &r, || Some("4242, 500\n".to_string()));
        assert_eq!(s, vec![(4242, "blender".to_string(), 500 * 1024 * 1024)]);
        let _ = std::fs::remove_dir_all(&r);
        let _ = std::fs::remove_dir_all(&modulo);
    }

    #[test]
    fn con_el_modulo_cargado_pero_sin_salida_de_nvidia_smi_no_hay_procesos() {
        let modulo = raiz("con-modulo-sin-salida");
        let s = procesos_nvidia_desde(&modulo, std::path::Path::new("/proc"), || None);
        assert!(s.is_empty());
        let _ = std::fs::remove_dir_all(&modulo);
    }

    #[test]
    fn el_nombre_sale_del_cmdline_y_la_vram_y_el_pid_se_propagan() {
        let r = raiz("cmdline");
        proceso(
            &r,
            100,
            Some(b"/usr/bin/blender\0--background\0"),
            Some("otro\n"),
        );
        let s = resolver_nvidia("100, 420\n", &r);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].0, 100);
        assert!(s[0].1.contains("blender"), "nombre: {}", s[0].1);
        assert_eq!(s[0].2, 420 * 1024 * 1024);
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn sin_cmdline_el_nombre_cae_al_comm() {
        let r = raiz("comm");
        proceso(&r, 7, None, Some("ollama\n"));
        let s = resolver_nvidia("7, 1\n", &r);
        assert_eq!(s[0].1, "ollama");
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn un_pid_sin_entrada_en_proc_queda_con_nombre_vacio_pero_no_se_pierde() {
        let r = raiz("sinproc");
        let s = resolver_nvidia("999, 5\n", &r);
        assert_eq!(s, vec![(999, String::new(), 5 * 1024 * 1024)]);
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn un_csv_vacio_da_lista_vacia() {
        let r = raiz("vacio");
        assert!(resolver_nvidia("", &r).is_empty());
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn varios_procesos_se_resuelven_cada_uno_con_su_nombre() {
        let r = raiz("varios");
        proceso(&r, 1, None, Some("uno\n"));
        proceso(&r, 2, None, Some("dos\n"));
        let s = resolver_nvidia("pid, used_memory\n1, 10\n2, 20\n", &r);
        let nombres: Vec<&str> = s.iter().map(|x| x.1.as_str()).collect();
        assert_eq!(nombres, vec!["uno", "dos"]);
        let _ = std::fs::remove_dir_all(&r);
    }
}

#[cfg(test)]
mod tests_salida_con_limite {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    fn lanzar(programa: &str, arg: Option<&str>) -> std::process::Child {
        let mut c = Command::new(programa);
        if let Some(a) = arg {
            c.arg(a);
        }
        c.stdout(Stdio::piped())
            .spawn()
            .expect("lanzar el subproceso")
    }

    #[test]
    fn un_proceso_que_termina_a_tiempo_devuelve_su_salida() {
        let r = salida_con_limite(lanzar("printf", Some("hola")), Duration::from_secs(5));
        assert_eq!(r, Some("hola".to_string()));
    }

    #[test]
    fn un_proceso_colgado_se_corta_al_llegar_al_limite_y_vuelve_rapido() {
        let hijo = lanzar("sleep", Some("30"));
        let pid = hijo.id();
        let inicio = Instant::now();
        let r = salida_con_limite(hijo, Duration::from_millis(100));
        assert_eq!(r, None);
        // Muerto y cosechado: ya no queda ni como zombie en /proc.
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "el proceso colgado quedó vivo o sin cosechar"
        );
        assert!(
            inicio.elapsed() < Duration::from_secs(5),
            "esperó al proceso en vez de cortarlo: {:?}",
            inicio.elapsed()
        );
    }

    #[test]
    fn un_proceso_con_error_no_devuelve_salida() {
        let r = salida_con_limite(lanzar("false", None), Duration::from_secs(5));
        assert_eq!(r, None);
    }
}
