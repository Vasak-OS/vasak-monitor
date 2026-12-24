//! Punto de entrada de una aplicación de VasakOS.
//!
//! Lo que hay acá no es decoración: cada pieza resuelve algo que en las
//! aplicaciones reales del escritorio se rompió al menos una vez.

pub mod comandos;
pub mod commands;
pub mod limpieza;
mod locales;
pub mod muestreo;
pub mod proyectos;
pub mod puertos;
pub mod registros;
pub mod servicios;

use tauri::Manager;

/// Con qué nombre se le pide al escritorio traer la ventana al frente.
const APP_ID: &str = "vasak-monitor";

/// Le pide al escritorio que ponga esta ventana adelante.
///
/// En Wayland un cliente **no puede** traerse solo al frente: el protocolo no lo
/// permite a propósito, para que ninguna ventana te robe el foco, y `set_focus`
/// termina en un `present()` de GTK que el compositor ignora sin un token de
/// activación. Una segunda invocación lanzada desde una terminal no tiene
/// ninguno que pasar. El único que puede traerla adelante es el compositor, y de
/// todo el escritorio el único que le habla es vasak-desktop: se le pide a él,
/// por `PresentApp`. Es el mismo mensaje que usan `vasak-settings` y `vasak-text`.
async fn pedir_al_frente() {
    let conexion = match zbus::Connection::session().await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[vasak-monitor] sin bus de sesión para pedir el frente: {e}");
            return;
        }
    };

    match present_app_message() {
        Ok(mensaje) => {
            if let Err(e) = conexion.send(&mensaje).await {
                eprintln!("[vasak-monitor] no se pudo pedir traer la ventana al frente: {e}");
            }
        }
        Err(e) => eprintln!("[vasak-monitor] no se pudo armar el pedido de traer al frente: {e}"),
    }
}

/// El pedido `PresentApp` al escritorio, sin mandarlo: separado para poder
/// probar que va sin esperar respuesta y sin arrancar el escritorio.
fn present_app_message() -> zbus::Result<zbus::message::Message> {
    zbus::message::Message::method_call("/org/vasak/os/Desktop", "PresentApp")
        .and_then(|b| b.destination("org.vasak.os.Desktop"))
        .and_then(|b| b.interface("org.vasak.os.Desktop"))
        .and_then(|b| b.with_flags(zbus::message::Flags::NoReplyExpected))
        // Y sin arrancar el escritorio si no está: abrir el monitor no tiene por
        // qué encenderlo. `NoReplyExpected` no evita esa activación, hace falta
        // decirlo aparte.
        .and_then(|b| b.with_flags(zbus::message::Flags::NoAutoStart))
        .and_then(|b| b.build(&(APP_ID,)))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // El idioma de la sesión. **Con la ruta explícita de los catálogos**:
        // el plugin sólo prueba rutas relativas al ejecutable y al directorio
        // de trabajo, y ninguna existe cuando el binario está en /usr/bin. Sin
        // esto, un paquete instalado muestra las claves crudas
        // («views.home.title») en lugar de los textos. Ver `locales.rs`.
        .plugin(tauri_plugin_i18n_vsk::init_with_path(
            Some(locales::idioma_del_sistema()),
            locales::directorio(),
        ))
        // El clic derecho abre el menú de VasakOS y no el del motor del
        // navegador, que ofrece «Recargar» e «Inspeccionar elemento».
        // El diario del sistema, con el nombre de esta aplicación. Va **primero**
        // de todos los plugins: instala el gancho de pánico, y un pánico mientras
        // arranca otro plugin es de los más probables y de los que menos rastro
        // dejan — sin esto sólo queda un volcado de núcleo sin símbolos.
        .plugin(tauri_plugin_vsk_journal::init())
        // Una sola ventana de monitor. Sin esto, reabrir vasak-monitor con la app
        // ya corriendo levantaba un segundo backend de Rust entero y otro WebKit
        // al lado, en vez de volver a la ventana que ya estaba. Ahora la segunda
        // invocación no dibuja nada: trae al frente la ventana viva y sale.
        //
        // El monitor no recibe argumentos de apertura, así que no hay nada que
        // rutear: alcanza con el foco.
        //
        // Va después del diario aunque la documentación del plugin sugiera
        // registrarlo primero: lo que se gana adelantándolo —que el segundo
        // proceso salga unos milisegundos más temprano— no compensa perder el
        // rastro de un pánico ocurrido justo ahí.
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            let Some(ventana) = app.get_webview_window("main") else {
                return;
            };

            // `set_focus` se llama igual aunque en Wayland no alcance: en otros
            // compositores sí funciona, y no cuesta nada. Lo que hace el trabajo
            // acá es el pedido al escritorio de la línea siguiente.
            let _ = ventana.unminimize();
            let _ = ventana.show();
            let _ = ventana.set_focus();
            tauri::async_runtime::spawn(pedir_al_frente());
        }))
        .plugin(tauri_plugin_vsk_contextual_menu::init())
        .plugin(tauri_plugin_config_manager::init())
        .plugin(tauri_plugin_vicons::init())
        .plugin(tauri_plugin_shell::init())
        .invoke_handler(tauri::generate_handler![
            commands::webkit::tune_webview,
            comandos::recursos,
            comandos::competencia_gpu,
            comandos::aplicaciones,
            comandos::cerrar,
            comandos::lista_de_servicios,
            comandos::accion_de_servicio,
            puertos::puertos_en_uso,
            comandos::recuperable,
            comandos::limpiar,
            comandos::limpiar_todo,
            comandos::proyectos_limpiables,
            comandos::medir_proyecto,
            comandos::borrar_proyecto,
            comandos::apps_del_diario,
            comandos::registros_de_vasakos,
            comandos::desplazamiento_horario,
        ])
        .run(tauri::generate_context!())
        .expect("error al ejecutar la aplicación");
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::message::Flags;

    #[test]
    fn el_pedido_al_frente_va_al_escritorio_sin_respuesta_ni_arranque() {
        let mensaje = present_app_message().expect("el pedido se arma");
        let cabecera = mensaje.header();
        assert_eq!(
            cabecera.destination().map(|d| d.as_str()),
            Some("org.vasak.os.Desktop")
        );
        assert_eq!(
            cabecera.interface().map(|i| i.as_str()),
            Some("org.vasak.os.Desktop")
        );
        assert_eq!(cabecera.member().map(|m| m.as_str()), Some("PresentApp"));
        assert_eq!(
            cabecera.path().map(|p| p.as_str()),
            Some("/org/vasak/os/Desktop")
        );
        let banderas = cabecera.primary().flags();
        assert!(banderas.contains(Flags::NoReplyExpected));
        assert!(banderas.contains(Flags::NoAutoStart));
        let (id,): (String,) = mensaje.body().deserialize().expect("cuerpo (s)");
        assert_eq!(id, APP_ID);
    }
}
