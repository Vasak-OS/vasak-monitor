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
//! El uso por proceso —qué programa compite por la VRAM, al estilo «Flow»— es
//! otra fuente (los `fdinfo` de cada `/proc/<pid>/fd` de DRM, que sin
//! privilegios sólo alcanzan a los procesos propios) y queda como seguimiento:
//! acá se mide la tarjeta entera, que es el número portable y el que se lee
//! igual que la CPU y la memoria.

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
