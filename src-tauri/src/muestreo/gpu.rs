//! La GPU: cuánta memoria de video está ocupada y cuánto está trabajando.
//!
//! No se asume un fabricante. Lo que se lee es la interfaz común de DRM en
//! `/sys/class/drm/card<N>/device/`, que el controlador `amdgpu` expone de la
//! forma más completa y portable: `mem_info_vram_used` y `mem_info_vram_total`
//! en bytes, y `gpu_busy_percent` de 0 a 100. Una tarjeta que no publica esos
//! archivos —una NVIDIA con el controlador propietario, que mide con su propia
//! herramienta, o una integrada vieja— simplemente no aparece, y la vista
//! muestra «no disponible» en lugar de ceros inventados (decisión 2: nada roto).
//!
//! El uso por proceso —qué programa compite por la VRAM, al estilo «Flow»— sale
//! de otra fuente: los `fdinfo` de cada `/proc/<pid>/fd` de DRM, que sin
//! privilegios sólo alcanzan a los procesos propios (en el escritorio de una
//! persona, casi todos). Ver [`cliente_de_fdinfo`] y [`agregar_procesos`] más
//! abajo. La tarjeta entera se sigue midiendo por sysfs, que es el número
//! portable y el que se lee igual que la CPU y la memoria.

use std::collections::{HashMap, HashSet};

/// Una tarjeta de video, con lo que hace falta para mostrarla.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Tarjeta {
    /// El controlador, leído del `uevent`: `amdgpu`, `i915`, … Es el nombre que
    /// se muestra cuando hay más de una tarjeta.
    pub driver: String,
    pub vram_usada: u64,
    pub vram_total: u64,
    /// `gpu_busy_percent`, o `None` cuando la tarjeta no lo publica: no es 0 %,
    /// es que no se sabe, y un 0 fijo diría que la GPU está siempre ociosa.
    pub uso: Option<f32>,
}

impl Tarjeta {
    /// El porcentaje de VRAM ocupada, o `None` si no se conoce el total.
    pub fn porcentaje_vram(&self) -> Option<f32> {
        if self.vram_total == 0 {
            return None;
        }
        Some((self.vram_usada as f32 / self.vram_total as f32 * 100.0).clamp(0.0, 100.0))
    }
}

/// Lee un entero de un archivo de sysfs: una sola línea con un número, con
/// espacios o un salto de línea alrededor.
pub fn entero_de(texto: &str) -> Option<u64> {
    texto.trim().parse().ok()
}

/// Lee `gpu_busy_percent`: un entero de 0 a 100. Se acota por si un controlador
/// informa algo fuera de rango, que dejaría la barra pasada de largo.
pub fn uso_de(texto: &str) -> Option<f32> {
    let valor: f32 = texto.trim().parse().ok()?;
    Some(valor.clamp(0.0, 100.0))
}

/// El nombre del controlador a partir del `uevent` de la tarjeta.
///
/// Trae líneas `CLAVE=valor`; la que interesa es `DRIVER=amdgpu`. Si no está se
/// devuelve vacío y quien llama usa un nombre genérico: no saber el controlador
/// no es razón para esconder una tarjeta que sí informa su memoria.
pub fn driver_de_uevent(texto: &str) -> String {
    texto
        .lines()
        .find_map(|l| l.strip_prefix("DRIVER="))
        .map(|d| d.trim().to_string())
        .unwrap_or_default()
}

/// Arma una tarjeta a partir del contenido de sus archivos de sysfs.
///
/// Devuelve `None` cuando no hay una VRAM total legible: sin ese número no hay
/// nada que mostrar, y es la señal de que esta tarjeta no expone su memoria —el
/// caso de «no disponible», no un error—.
pub fn tarjeta_de(vram_total: &str, vram_usada: &str, busy: &str, uevent: &str) -> Option<Tarjeta> {
    let vram_total = entero_de(vram_total).filter(|t| *t > 0)?;
    // La usada puede faltar, o venir mayor que el total en una lectura cruzada;
    // se acota para que el porcentaje no se pase de 100.
    let vram_usada = entero_de(vram_usada).unwrap_or(0).min(vram_total);
    Some(Tarjeta {
        driver: driver_de_uevent(uevent),
        vram_usada,
        vram_total,
        uso: uso_de(busy),
    })
}

/// Si una entrada de `/sys/class/drm` es una tarjeta —`card0`, `card1`— y no un
/// conector —`card1-DP-1`— ni el nodo de render —`renderD128`—. Sólo las
/// tarjetas publican la memoria de video.
pub fn es_tarjeta(nombre: &str) -> bool {
    nombre
        .strip_prefix("card")
        .is_some_and(|resto| !resto.is_empty() && resto.bytes().all(|b| b.is_ascii_digit()))
}

// ── Uso por proceso (competencia por VRAM, estilo «Flow») ──────────────────
//
// El kernel publica, por cada fd de DRM abierto, un `fdinfo` en
// `/proc/<pid>/fdinfo/<fd>` con líneas `clave:\t<valor>`. Las que interesan son
// comunes a amdgpu e Intel: `drm-driver`, `drm-client-id`, la memoria residente
// (`drm-resident-vram`) y el tiempo de cada motor (`drm-engine-*`, en
// nanosegundos acumulados). Con eso se arma quién usa la GPU y cuánta VRAM, sin
// más privilegios que ver los procesos propios.

/// Un cliente DRM: lo que un proceso tiene abierto contra la GPU, leído de uno
/// de sus `fdinfo`.
///
/// Un proceso puede tener varios fds del mismo cliente (mismo `client-id`), y un
/// cliente puede compartirse entre un proceso y sus hijos; por eso la memoria se
/// deduplica por `client-id` al agregar, para no contarla dos veces.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ClienteDrm {
    pub driver: String,
    /// `drm-client-id`: identifica el cliente. `None` cuando no se publica, y
    /// entonces no se puede deduplicar ni seguir su uso entre muestras.
    pub client_id: Option<u64>,
    /// La VRAM residente del cliente, en bytes.
    pub vram: u64,
    /// El tiempo de motor acumulado (`drm-engine-*`), en nanosegundos. Es un
    /// contador que sólo crece; el uso se saca como diferencia entre muestras.
    pub engine_ns: u64,
}

/// El valor numérico de una línea de `fdinfo`, llevado a bytes.
///
/// La memoria viene como `102184 KiB` y el tiempo de motor como
/// `47864472566 ns`. Se toma el primer número y se aplica la unidad: KiB, MiB y
/// GiB pasan a bytes; `ns` o sin unidad quedan tal cual (los nanosegundos no son
/// bytes, pero comparten el formato de línea y el mismo lector sirve).
pub fn valor_de_fdinfo(valor: &str) -> Option<u64> {
    let mut campos = valor.split_whitespace();
    let numero: u64 = campos.next()?.parse().ok()?;
    let factor = match campos.next() {
        Some("KiB") => 1024,
        Some("MiB") => 1024 * 1024,
        Some("GiB") => 1024 * 1024 * 1024,
        _ => 1,
    };
    Some(numero.saturating_mul(factor))
}

/// Interpreta el `fdinfo` de un fd.
///
/// Devuelve `None` cuando no es un fd de DRM —no tiene `drm-driver`—, que es la
/// enorme mayoría de los fds de un proceso: así, quien recorre `/proc` filtra
/// con sólo intentar interpretar cada uno. La VRAM se toma de `drm-resident-vram`
/// (lo que de verdad está en la tarjeta ahora); `drm-memory-vram` es el nombre
/// viejo de amdgpu para lo mismo, y `drm-total-vram` —lo pedido, que puede ser
/// mayor— sólo se usa si los otros dos no están.
pub fn cliente_de_fdinfo(texto: &str) -> Option<ClienteDrm> {
    let mut driver = None;
    let mut client_id = None;
    let mut vram = None;
    let mut vram_respaldo = None;
    let mut engine_ns: u64 = 0;

    for linea in texto.lines() {
        let Some((clave, valor)) = linea.split_once(':') else {
            continue;
        };
        let clave = clave.trim();
        let valor = valor.trim();
        match clave {
            "drm-driver" => driver = Some(valor.to_string()),
            "drm-client-id" => client_id = valor.parse().ok(),
            "drm-resident-vram" => vram = valor_de_fdinfo(valor),
            "drm-memory-vram" if vram.is_none() => vram = valor_de_fdinfo(valor),
            "drm-total-vram" => vram_respaldo = valor_de_fdinfo(valor),
            _ if clave.starts_with("drm-engine-") => {
                engine_ns = engine_ns.saturating_add(valor_de_fdinfo(valor).unwrap_or(0));
            }
            _ => {}
        }
    }

    Some(ClienteDrm {
        driver: driver?,
        client_id,
        vram: vram.or(vram_respaldo).unwrap_or(0),
        engine_ns,
    })
}

/// Un proceso y cuánto le pesa a la GPU: la VRAM que ocupa y, si se pudo medir,
/// cuánto la hizo trabajar desde la muestra anterior.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcesoGpu {
    pub pid: u32,
    pub nombre: String,
    pub vram: u64,
    /// `None` en la primera muestra del proceso: el uso es una diferencia de
    /// tiempo de motor, y sin muestra anterior no hay con qué compararlo.
    pub uso: Option<f32>,
}

/// Junta los clientes DRM por proceso para la vista de competencia por VRAM.
///
/// Deduplica por `drm-client-id` —un cliente compartido entre fds, o entre un
/// proceso y sus hijos, se cuenta una sola vez— y suma la VRAM de cada proceso.
/// El uso de GPU sale de la diferencia del tiempo de motor contra `previo`,
/// repartida sobre el tiempo real transcurrido. Devuelve también el mapa de
/// tiempos de esta muestra, que es el `previo` de la próxima.
///
/// `previo` y `transcurrido_ns` se inyectan en lugar de guardarse acá para que la
/// función sea pura: se prueba con muestras y relojes de mentira, sin estado.
pub fn agregar_procesos(
    muestras: Vec<(u32, String, ClienteDrm)>,
    previo: &HashMap<u64, u64>,
    transcurrido_ns: u64,
) -> (Vec<ProcesoGpu>, HashMap<u64, u64>) {
    struct Acumulado {
        nombre: String,
        vram: u64,
        delta_ns: u64,
        tenia_previo: bool,
    }

    let mut por_pid: HashMap<u32, Acumulado> = HashMap::new();
    let mut vistos: HashSet<u64> = HashSet::new();
    let mut ahora: HashMap<u64, u64> = HashMap::new();

    for (pid, nombre, cliente) in muestras {
        // Sin client-id no se puede deduplicar ni seguir el uso: se ignora, que
        // es mejor que contar la misma memoria dos veces.
        let Some(id) = cliente.client_id else {
            continue;
        };
        if !vistos.insert(id) {
            continue;
        }
        ahora.insert(id, cliente.engine_ns);

        let acc = por_pid.entry(pid).or_insert_with(|| Acumulado {
            nombre,
            vram: 0,
            delta_ns: 0,
            tenia_previo: false,
        });
        acc.vram = acc.vram.saturating_add(cliente.vram);
        if let Some(antes) = previo.get(&id) {
            acc.delta_ns = acc
                .delta_ns
                .saturating_add(cliente.engine_ns.saturating_sub(*antes));
            acc.tenia_previo = true;
        }
    }

    let mut procesos: Vec<ProcesoGpu> = por_pid
        .into_iter()
        .map(|(pid, acc)| {
            let uso = if acc.tenia_previo && transcurrido_ns > 0 {
                let fraccion = acc.delta_ns as f64 / transcurrido_ns as f64 * 100.0;
                Some(fraccion.clamp(0.0, 100.0) as f32)
            } else {
                None
            };
            ProcesoGpu {
                pid,
                nombre: acc.nombre,
                vram: acc.vram,
                uso,
            }
        })
        .collect();

    procesos.sort_by(orden_competencia);

    (procesos, ahora)
}

/// El orden de la competencia por VRAM: de mayor a menor memoria —es lo que se
/// busca, quién se la está llevando— con el pid de desempate para que el orden
/// sea estable entre muestras con VRAM igual y no dependa del azar del recorrido.
fn orden_competencia(a: &ProcesoGpu, b: &ProcesoGpu) -> std::cmp::Ordering {
    b.vram.cmp(&a.vram).then(a.pid.cmp(&b.pid))
}

// ── NVIDIA (competencia por VRAM con el controlador propietario) ────────────
//
// El controlador propietario de NVIDIA no publica la VRAM por proceso en los
// `fdinfo` de DRM como lo hacen amdgpu e Intel, así que el camino de arriba no la
// ve. La mide con su propia herramienta: `nvidia-smi
// --query-compute-apps=pid,used_memory --format=csv`, una fila por proceso que
// ocupa memoria de la GPU. Acá va sólo el parseo de esa salida y la fusión con
// los procesos del camino DRM; detectar si hay NVIDIA y llamar al programa queda
// en `comandos.rs`, para que esto sea lógica pura y se pruebe con fixtures, sin
// hardware NVIDIA.

/// Un proceso que ocupa VRAM según `nvidia-smi`.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcesoNvidia {
    pub pid: u32,
    pub vram: u64,
}

/// El valor de memoria de una fila de `nvidia-smi`, llevado a bytes.
///
/// Con `--format=csv,nounits` viene un número pelado en MiB (`420`); con el
/// formato por omisión, con la unidad (`420 MiB`). Se toleran las dos: sin unidad
/// se asume MiB, que es lo que informa `nvidia-smi`. `[N/A]` —la memoria que el
/// controlador no pudo medir— no es un número y devuelve `None`.
fn mem_nvidia_a_bytes(valor: &str) -> Option<u64> {
    let mut campos = valor.split_whitespace();
    let numero: u64 = campos.next()?.parse().ok()?;
    let factor = match campos.next() {
        Some("KiB") => 1024,
        Some("GiB") => 1024 * 1024 * 1024,
        // Sin unidad (`nounits`) o `MiB`: nvidia-smi informa la memoria en MiB.
        _ => 1024 * 1024,
    };
    Some(numero.saturating_mul(factor))
}

/// Parsea la salida CSV de `nvidia-smi --query-compute-apps=pid,used_memory`.
///
/// Una fila por proceso: `<pid>, <memoria>`. Una cabecera (`pid, ...`) o una fila
/// sin un pid numérico no es un proceso y se saltea —así el parseo tolera el
/// formato con y sin `noheader`—. Una memoria ilegible (`[N/A]`) también se
/// saltea: un proceso sin un número de VRAM no compite por nada y no entra
/// (decisión 2: lo que no se puede medir no se muestra, no se inventa un cero).
pub fn procesos_nvidia_de(csv: &str) -> Vec<ProcesoNvidia> {
    csv.lines().filter_map(fila_nvidia).collect()
}

fn fila_nvidia(fila: &str) -> Option<ProcesoNvidia> {
    let mut campos = fila.split(',');
    let pid: u32 = campos.next()?.trim().parse().ok()?;
    let vram = mem_nvidia_a_bytes(campos.next()?.trim())?;
    Some(ProcesoNvidia { pid, vram })
}

/// Suma los procesos de NVIDIA a los que ya salieron del camino DRM.
///
/// NVIDIA se mide aparte porque su controlador propietario no publica la VRAM por
/// proceso en los `fdinfo` de DRM. Un pid que ya venía por DRM —un equipo híbrido
/// Intel+NVIDIA, donde el proceso abrió las dos tarjetas— suma la VRAM de ambas:
/// es la memoria de video total que retiene. Un pid nuevo entra como proceso
/// propio, sin uso (`nvidia-smi` no da el porcentaje por proceso por esta vía).
/// Los que no ocupan memoria no entran. Reordena por VRAM, igual que
/// [`agregar_procesos`], para que la lista quede consistente.
///
/// Es pura —toma la lista ya armada y los procesos de NVIDIA, con su nombre ya
/// resuelto por quien llama— para probar la fusión con fixtures, sin hardware.
pub fn fusionar_nvidia(
    mut procesos: Vec<ProcesoGpu>,
    nvidia: Vec<(u32, String, u64)>,
) -> Vec<ProcesoGpu> {
    let mut indice: HashMap<u32, usize> = procesos
        .iter()
        .enumerate()
        .map(|(i, p)| (p.pid, i))
        .collect();

    for (pid, nombre, vram) in nvidia {
        if vram == 0 {
            continue;
        }
        match indice.get(&pid) {
            Some(&i) => procesos[i].vram = procesos[i].vram.saturating_add(vram),
            None => {
                indice.insert(pid, procesos.len());
                procesos.push(ProcesoGpu {
                    pid,
                    nombre,
                    vram,
                    uso: None,
                });
            }
        }
    }

    procesos.sort_by(orden_competencia);
    procesos
}

#[cfg(test)]
mod tests {
    use super::*;

    const UEVENT_AMD: &str = "DRIVER=amdgpu\nPCI_CLASS=30000\nPCI_ID=1002:15D8\n";

    #[test]
    fn una_tarjeta_amdgpu_real_se_lee_completa() {
        let t = tarjeta_de("2147483648\n", "1862414336\n", "13\n", UEVENT_AMD).unwrap();
        assert_eq!(t.driver, "amdgpu");
        assert_eq!(t.vram_total, 2_147_483_648);
        assert_eq!(t.vram_usada, 1_862_414_336);
        assert_eq!(t.uso, Some(13.0));
        let pct = t.porcentaje_vram().unwrap();
        assert!((pct - 86.73).abs() < 0.01, "porcentaje inesperado: {pct}");
    }

    #[test]
    fn sin_vram_total_legible_la_tarjeta_no_esta_disponible() {
        assert_eq!(tarjeta_de("", "100", "5", UEVENT_AMD), None);
        assert_eq!(tarjeta_de("\n", "100", "5", UEVENT_AMD), None);
        assert_eq!(tarjeta_de("N/A", "100", "5", UEVENT_AMD), None);
    }

    #[test]
    fn una_vram_total_en_cero_no_es_una_tarjeta() {
        assert_eq!(tarjeta_de("0", "0", "5", UEVENT_AMD), None);
    }

    #[test]
    fn sin_gpu_busy_percent_el_uso_es_desconocido_y_no_cero() {
        let t = tarjeta_de("1000", "500", "", UEVENT_AMD).unwrap();
        assert_eq!(t.uso, None);
        let t = tarjeta_de("1000", "500", "basura", UEVENT_AMD).unwrap();
        assert_eq!(t.uso, None);
    }

    #[test]
    fn un_uso_en_cero_es_cero_y_no_desconocido() {
        assert_eq!(uso_de("0\n"), Some(0.0));
    }

    #[test]
    fn un_uevent_sin_driver_da_nombre_vacio() {
        assert_eq!(driver_de_uevent("PCI_CLASS=30000\n"), "");
        assert_eq!(driver_de_uevent(""), "");
        let t = tarjeta_de("1000", "500", "1", "PCI_ID=1:2\n").unwrap();
        assert_eq!(t.driver, "");
    }

    #[test]
    fn el_driver_se_encuentra_entre_otras_lineas() {
        assert_eq!(driver_de_uevent("A=b\nDRIVER=i915\nC=d\n"), "i915");
    }

    #[test]
    fn los_espacios_y_saltos_de_linea_no_rompen_los_enteros() {
        assert_eq!(entero_de("  42\n"), Some(42));
        assert_eq!(entero_de("\t7 \r\n"), Some(7));
        assert_eq!(entero_de("abc"), None);
        assert_eq!(entero_de("-3"), None);
        assert_eq!(entero_de(""), None);
    }

    #[test]
    fn un_uso_fuera_de_rango_se_acota_entre_0_y_100() {
        assert_eq!(uso_de("150"), Some(100.0));
        assert_eq!(uso_de("-5"), Some(0.0));
        assert_eq!(uso_de(" 55 \n"), Some(55.0));
    }

    #[test]
    fn una_vram_usada_mayor_que_el_total_se_acota() {
        let t = tarjeta_de("1000", "5000", "1", UEVENT_AMD).unwrap();
        assert_eq!(t.vram_usada, 1000);
        assert_eq!(t.porcentaje_vram(), Some(100.0));
    }

    #[test]
    fn una_vram_usada_ilegible_cuenta_como_cero_sin_esconder_la_tarjeta() {
        let t = tarjeta_de("1000", "", "1", UEVENT_AMD).unwrap();
        assert_eq!(t.vram_usada, 0);
        assert_eq!(t.porcentaje_vram(), Some(0.0));
    }

    #[test]
    fn el_porcentaje_de_vram_con_total_cero_es_desconocido() {
        assert_eq!(Tarjeta::default().porcentaje_vram(), None);
    }

    #[test]
    fn solo_las_tarjetas_cuentan_no_los_conectores_ni_el_render() {
        assert!(es_tarjeta("card0"));
        assert!(es_tarjeta("card1"));
        assert!(es_tarjeta("card12"));
        assert!(!es_tarjeta("card1-DP-1"));
        assert!(!es_tarjeta("renderD128"));
        assert!(!es_tarjeta("card"));
        assert!(!es_tarjeta(""));
        assert!(!es_tarjeta("version"));
    }
}

#[cfg(test)]
mod tests_procesos {
    use super::*;

    /// El `fdinfo` de un fd de amdgpu, tal como lo publica el kernel (leído en
    /// hardware real).
    const FDINFO_AMD: &str = "pos:\t0\n\
drm-driver:\tamdgpu\n\
drm-client-id:\t115\n\
drm-pdev:\t0000:64:00.0\n\
drm-total-vram:\t114296 KiB\n\
drm-shared-vram:\t103144 KiB\n\
drm-resident-vram:\t102184 KiB\n\
drm-memory-vram:\t102184 KiB\n\
drm-memory-gtt: \t33124 KiB\n\
drm-engine-gfx:\t47864472566 ns\n\
drm-engine-compute:\t140792194 ns\n";

    fn cliente(id: Option<u64>, vram: u64, engine_ns: u64) -> ClienteDrm {
        ClienteDrm {
            driver: "amdgpu".to_string(),
            client_id: id,
            vram,
            engine_ns,
        }
    }

    fn muestra(pid: u32, nombre: &str, c: ClienteDrm) -> (u32, String, ClienteDrm) {
        (pid, nombre.to_string(), c)
    }

    // --- valor_de_fdinfo ---

    #[test]
    fn los_kib_de_fdinfo_pasan_a_bytes() {
        assert_eq!(valor_de_fdinfo("102184 KiB"), Some(104_636_416));
    }

    #[test]
    fn los_mib_y_gib_de_fdinfo_pasan_a_bytes() {
        assert_eq!(valor_de_fdinfo("5 MiB"), Some(5_242_880));
        assert_eq!(valor_de_fdinfo("2 GiB"), Some(2_147_483_648));
    }

    #[test]
    fn los_nanosegundos_de_fdinfo_quedan_sin_cambio() {
        assert_eq!(valor_de_fdinfo("47864472566 ns"), Some(47_864_472_566));
    }

    #[test]
    fn un_valor_de_fdinfo_sin_unidad_queda_tal_cual() {
        assert_eq!(valor_de_fdinfo("0"), Some(0));
        assert_eq!(valor_de_fdinfo("42"), Some(42));
    }

    #[test]
    fn un_valor_de_fdinfo_ilegible_es_desconocido() {
        assert_eq!(valor_de_fdinfo("basura"), None);
        assert_eq!(valor_de_fdinfo(""), None);
        assert_eq!(valor_de_fdinfo("-3"), None);
    }

    #[test]
    fn un_valor_de_fdinfo_enorme_satura_y_no_desborda() {
        assert_eq!(
            valor_de_fdinfo(&format!("{} GiB", u64::MAX)),
            Some(u64::MAX)
        );
    }

    // --- cliente_de_fdinfo ---

    #[test]
    fn el_fdinfo_real_de_amdgpu_se_lee_completo() {
        let c = cliente_de_fdinfo(FDINFO_AMD).unwrap();
        assert_eq!(c.driver, "amdgpu");
        assert_eq!(c.client_id, Some(115));
        assert_eq!(c.vram, 102_184 * 1024);
        assert_eq!(c.engine_ns, 47_864_472_566 + 140_792_194);
    }

    #[test]
    fn un_fd_que_no_es_de_drm_no_es_un_cliente() {
        assert_eq!(
            cliente_de_fdinfo("pos:\t0\nflags:\t02\nmnt_id:\t15\n"),
            None
        );
        assert_eq!(cliente_de_fdinfo(""), None);
    }

    #[test]
    fn sin_client_id_el_cliente_no_se_puede_identificar() {
        let c = cliente_de_fdinfo("drm-driver: i915\ndrm-resident-vram: 4 KiB\n").unwrap();
        assert_eq!(c.client_id, None);
        assert_eq!(c.vram, 4096);
    }

    #[test]
    fn con_solo_total_vram_se_usa_ese() {
        let c = cliente_de_fdinfo("drm-driver: x\ndrm-total-vram: 8 KiB\n").unwrap();
        assert_eq!(c.vram, 8192);
    }

    #[test]
    fn la_vram_residente_gana_aunque_aparezca_despues() {
        let texto = "drm-driver: x\n\
drm-total-vram: 300 KiB\n\
drm-memory-vram: 200 KiB\n\
drm-resident-vram: 100 KiB\n";
        assert_eq!(cliente_de_fdinfo(texto).unwrap().vram, 100 * 1024);
    }

    #[test]
    fn la_vram_residente_gana_aunque_aparezca_antes_que_la_memory() {
        let texto = "drm-driver: x\ndrm-resident-vram: 100 KiB\ndrm-memory-vram: 200 KiB\n";
        assert_eq!(cliente_de_fdinfo(texto).unwrap().vram, 100 * 1024);
    }

    #[test]
    fn la_vram_memory_gana_sobre_la_total() {
        let texto = "drm-driver: x\ndrm-memory-vram: 200 KiB\ndrm-total-vram: 300 KiB\n";
        assert_eq!(cliente_de_fdinfo(texto).unwrap().vram, 200 * 1024);
        let al_reves = "drm-driver: x\ndrm-total-vram: 300 KiB\ndrm-memory-vram: 200 KiB\n";
        assert_eq!(cliente_de_fdinfo(al_reves).unwrap().vram, 200 * 1024);
    }

    #[test]
    fn los_espacios_raros_de_fdinfo_se_toleran() {
        let texto =
            "drm-driver: \t amdgpu\ndrm-memory-gtt: \t33124 KiB\ndrm-resident-vram:  \t 7 KiB \n";
        let c = cliente_de_fdinfo(texto).unwrap();
        assert_eq!(c.driver, "amdgpu");
        assert_eq!(c.vram, 7 * 1024);
    }

    #[test]
    fn sin_lineas_de_motor_el_tiempo_es_cero() {
        let c = cliente_de_fdinfo("drm-driver: x\ndrm-client-id: 1\n").unwrap();
        assert_eq!(c.engine_ns, 0);
    }

    // --- agregar_procesos ---

    #[test]
    fn un_cliente_repetido_en_dos_fds_se_cuenta_una_vez() {
        let m = vec![
            muestra(10, "a", cliente(Some(1), 1000, 0)),
            muestra(10, "a", cliente(Some(1), 1000, 0)),
        ];
        let (p, _) = agregar_procesos(m, &HashMap::new(), 0);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].vram, 1000);
    }

    #[test]
    fn un_cliente_compartido_entre_pids_lo_cuenta_el_primer_pid() {
        let m = vec![
            muestra(10, "padre", cliente(Some(1), 1000, 0)),
            muestra(20, "hijo", cliente(Some(1), 1000, 0)),
        ];
        let (p, _) = agregar_procesos(m, &HashMap::new(), 0);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].pid, 10);
        assert_eq!(p[0].nombre, "padre");
    }

    #[test]
    fn la_vram_de_clientes_distintos_del_mismo_pid_se_suma() {
        let m = vec![
            muestra(10, "a", cliente(Some(1), 1000, 0)),
            muestra(10, "a", cliente(Some(2), 500, 0)),
        ];
        let (p, _) = agregar_procesos(m, &HashMap::new(), 0);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].vram, 1500);
    }

    #[test]
    fn en_la_primera_muestra_el_uso_es_desconocido() {
        let m = vec![muestra(10, "a", cliente(Some(1), 1, 5_000))];
        let (p, _) = agregar_procesos(m, &HashMap::new(), 1_000_000_000);
        assert_eq!(p[0].uso, None);
    }

    #[test]
    fn sin_tiempo_transcurrido_el_uso_es_desconocido() {
        let previo = HashMap::from([(1, 0)]);
        let m = vec![muestra(10, "a", cliente(Some(1), 1, 5_000))];
        let (p, _) = agregar_procesos(m, &previo, 0);
        assert_eq!(p[0].uso, None);
    }

    #[test]
    fn el_uso_es_la_diferencia_de_motor_sobre_el_tiempo_transcurrido() {
        let previo = HashMap::from([(1, 1_000_000_000)]);
        let m = vec![muestra(10, "a", cliente(Some(1), 1, 1_250_000_000))];
        let (p, _) = agregar_procesos(m, &previo, 1_000_000_000);
        assert_eq!(p[0].uso, Some(25.0));
    }

    #[test]
    fn el_uso_de_varios_clientes_del_proceso_se_suma() {
        let previo = HashMap::from([(1, 0), (2, 0)]);
        let m = vec![
            muestra(10, "a", cliente(Some(1), 1, 100)),
            muestra(10, "a", cliente(Some(2), 1, 200)),
        ];
        let (p, _) = agregar_procesos(m, &previo, 1000);
        assert_eq!(p[0].uso, Some(30.0));
    }

    #[test]
    fn el_uso_nunca_pasa_de_cien() {
        let previo = HashMap::from([(1, 0)]);
        let m = vec![muestra(10, "a", cliente(Some(1), 1, 5_000))];
        let (p, _) = agregar_procesos(m, &previo, 1_000);
        assert_eq!(p[0].uso, Some(100.0));
    }

    #[test]
    fn un_delta_igual_al_tiempo_transcurrido_es_cien() {
        let previo = HashMap::from([(1, 0)]);
        let m = vec![muestra(10, "a", cliente(Some(1), 1, 1_000))];
        let (p, _) = agregar_procesos(m, &previo, 1_000);
        assert_eq!(p[0].uso, Some(100.0));
    }

    #[test]
    fn un_contador_que_retrocede_da_uso_cero_y_no_desborda() {
        let previo = HashMap::from([(1, 9_000)]);
        let m = vec![muestra(10, "a", cliente(Some(1), 1, 100))];
        let (p, _) = agregar_procesos(m, &previo, 1_000);
        assert_eq!(p[0].uso, Some(0.0));
    }

    #[test]
    fn los_clientes_sin_client_id_se_ignoran() {
        let m = vec![
            muestra(10, "sin", cliente(None, 9999, 0)),
            muestra(20, "con", cliente(Some(1), 10, 0)),
        ];
        let (p, ahora) = agregar_procesos(m, &HashMap::new(), 0);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].pid, 20);
        assert_eq!(ahora.len(), 1);
    }

    #[test]
    fn los_procesos_salen_por_vram_descendente_con_el_pid_de_desempate() {
        let m = vec![
            muestra(30, "c", cliente(Some(3), 500, 0)),
            muestra(10, "a", cliente(Some(1), 100, 0)),
            muestra(20, "b", cliente(Some(2), 500, 0)),
            muestra(40, "d", cliente(Some(4), 900, 0)),
        ];
        let (p, _) = agregar_procesos(m, &HashMap::new(), 0);
        let pids: Vec<u32> = p.iter().map(|x| x.pid).collect();
        assert_eq!(pids, vec![40, 20, 30, 10]);
    }

    #[test]
    fn con_la_misma_vram_el_orden_es_por_pid_y_no_depende_del_azar() {
        // Con muchos empates, un orden que dependiera del recorrido del mapa
        // interno saldría desordenado casi siempre.
        let m: Vec<_> = (1..=12u32)
            .rev()
            .map(|pid| muestra(pid, "p", cliente(Some(pid as u64), 700, 0)))
            .collect();
        let (p, _) = agregar_procesos(m, &HashMap::new(), 0);
        let pids: Vec<u32> = p.iter().map(|x| x.pid).collect();
        assert_eq!(pids, (1..=12).collect::<Vec<u32>>());
    }

    #[test]
    fn el_mapa_devuelto_es_el_tiempo_de_motor_actual_por_cliente() {
        let previo = HashMap::from([(1, 1), (99, 7)]);
        let m = vec![
            muestra(10, "a", cliente(Some(1), 1, 500)),
            muestra(20, "b", cliente(Some(2), 1, 800)),
        ];
        let (_, ahora) = agregar_procesos(m, &previo, 1000);
        assert_eq!(ahora, HashMap::from([(1, 500), (2, 800)]));
    }
}

#[cfg(test)]
mod tests_nvidia {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    fn pg(pid: u32, nombre: &str, vram: u64, uso: Option<f32>) -> ProcesoGpu {
        ProcesoGpu {
            pid,
            nombre: nombre.to_string(),
            vram,
            uso,
        }
    }

    fn nv(pid: u32, nombre: &str, vram: u64) -> (u32, String, u64) {
        (pid, nombre.to_string(), vram)
    }

    #[test]
    fn varios_procesos_de_nvidia_se_leen_con_su_vram_en_bytes() {
        let p = procesos_nvidia_de("1234, 420\n5678, 1024\n");
        assert_eq!(
            p,
            vec![
                ProcesoNvidia {
                    pid: 1234,
                    vram: 420 * MIB
                },
                ProcesoNvidia {
                    pid: 5678,
                    vram: 1024 * MIB
                },
            ]
        );
    }

    #[test]
    fn sin_procesos_la_lista_es_vacia() {
        assert!(procesos_nvidia_de("").is_empty());
        assert!(procesos_nvidia_de("\n\n").is_empty());
    }

    #[test]
    fn la_cabecera_se_saltea() {
        let p = procesos_nvidia_de("pid, used_memory [MiB]\n42, 10\n");
        assert_eq!(
            p,
            vec![ProcesoNvidia {
                pid: 42,
                vram: 10 * MIB
            }]
        );
    }

    #[test]
    fn una_fila_malformada_se_saltea_sin_romper_las_demas() {
        let p = procesos_nvidia_de("basura\n,\n77\nabc, 5\n42, 10\n");
        assert_eq!(
            p,
            vec![ProcesoNvidia {
                pid: 42,
                vram: 10 * MIB
            }]
        );
    }

    #[test]
    fn la_memoria_no_disponible_se_saltea() {
        let p = procesos_nvidia_de("10, [N/A]\n11, 8\n");
        assert_eq!(
            p,
            vec![ProcesoNvidia {
                pid: 11,
                vram: 8 * MIB
            }]
        );
    }

    #[test]
    fn las_unidades_kib_mib_y_gib_se_llevan_a_bytes() {
        let p = procesos_nvidia_de("1, 512 KiB\n2, 3 MiB\n3, 2 GiB\n4, 7\n");
        let vram: Vec<u64> = p.iter().map(|x| x.vram).collect();
        assert_eq!(vram, vec![512 * 1024, 3 * MIB, 2 * 1024 * MIB, 7 * MIB]);
    }

    #[test]
    fn un_valor_enorme_satura_sin_desbordar() {
        let p = procesos_nvidia_de(&format!("1, {}\n", u64::MAX));
        assert_eq!(
            p,
            vec![ProcesoNvidia {
                pid: 1,
                vram: u64::MAX
            }]
        );
    }

    #[test]
    fn un_pid_nuevo_de_nvidia_entra_sin_uso() {
        let r = fusionar_nvidia(vec![], vec![nv(9, "juego", 500)]);
        assert_eq!(r, vec![pg(9, "juego", 500, None)]);
    }

    #[test]
    fn un_pid_que_ya_venia_por_drm_suma_la_vram_y_conserva_nombre_y_uso() {
        let drm = vec![pg(9, "juego", 300, Some(12.5))];
        let r = fusionar_nvidia(drm, vec![nv(9, "otro", 200)]);
        assert_eq!(r, vec![pg(9, "juego", 500, Some(12.5))]);
    }

    #[test]
    fn la_vram_cero_de_nvidia_se_ignora() {
        let r = fusionar_nvidia(
            vec![pg(1, "a", 10, None)],
            vec![nv(2, "b", 0), nv(1, "a", 0)],
        );
        assert_eq!(r, vec![pg(1, "a", 10, None)]);
    }

    #[test]
    fn dos_filas_del_mismo_pid_nuevo_se_suman_en_una_entrada() {
        let r = fusionar_nvidia(vec![], vec![nv(5, "x", 100), nv(5, "x", 50)]);
        assert_eq!(r, vec![pg(5, "x", 150, None)]);
    }

    #[test]
    fn la_fusion_reordena_por_vram_con_el_pid_de_desempate() {
        let drm = vec![pg(10, "a", 100, None), pg(20, "b", 900, None)];
        let r = fusionar_nvidia(drm, vec![nv(30, "c", 900), nv(5, "d", 100), nv(10, "a", 1)]);
        let pids: Vec<u32> = r.iter().map(|p| p.pid).collect();
        // 900: pid 20 y 30 (desempate por pid); 101: pid 10; 100: pid 5.
        assert_eq!(pids, vec![20, 30, 10, 5]);
    }

    #[test]
    fn un_proceso_drm_sin_nvidia_queda_igual() {
        let drm = vec![pg(1, "a", 10, Some(3.0))];
        let r = fusionar_nvidia(drm.clone(), vec![]);
        assert_eq!(r, drm);
    }

    #[test]
    fn la_suma_de_vram_entre_drm_y_nvidia_satura() {
        let r = fusionar_nvidia(vec![pg(1, "a", u64::MAX, None)], vec![nv(1, "a", 10)]);
        assert_eq!(r[0].vram, u64::MAX);
    }
}
