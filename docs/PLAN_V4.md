# TotalControllerAI: auditoría y plan técnico v4

Fecha: 2026-12-23. Base auditada: commit `d32c706`. La auditoría se hizo sin modificar código; el avance se anota en cada fase.

## 1. Resumen

El motor ya es rápido: casi todas las operaciones de código responden en menos de 10 ms. Lo que limita al LLM es otra cosa:

1. **Pierde la señal que más importa.** Un test de Rust que falla puede llegar sin el nombre del test ni el panic. La salida larga de un comando pierde el final, donde suele estar el error.
2. **El rollback no siempre revierte.** Si un batch crea archivos y la verificación falla, esos archivos se quedan en disco.
3. **El servidor atiende una sola petición a la vez.** Un LSP colgado bloquea todo el MCP, y mientras corre un comando no hay progreso ni cancelación.
4. **El modo de solo lectura del puente HTTP se puede saltar** usando los alias `exo_*`.

Orden recomendado: primero estos fallos (fase 0), después el runtime de eventos (fase 1), que es la base del ahorro de tokens, la concurrencia y el Orbe. Añadir herramientas antes de eso multiplicaría los problemas.

**Cómo leer la evidencia**

- **[R] Reproducido**: ejecutado contra el binario instalado, con datos y repositorios temporales aislados.
- **[C] Código**: comprobado leyendo el código, no ejecutado.
- **[T] Telemetría**: 1.714 llamadas guardadas en `memory/trajectories.jsonl`. Incluye tráfico de los propios benchmarks, así que orienta, pero no es una muestra limpia de uso real.
- **Objetivo**: propuesta aún sin medir.

No se ejecutó `cargo test`, ni se probó Blender Live con una sesión real abierta, ni se tocó el escritorio salvo lecturas.

## 2. Mapa de hallazgos

### 2.1 Subsistemas

| Subsistema | Qué hace hoy | Integración | Límite principal |
|---|---|---|---|
| `exo-mcp` (`main.rs`, `mcp_server.rs`, `catalog.rs`) | JSON-RPC por stdio, 18 herramientas, alias `exo_*` | Punto único de entrada | Bucle síncrono; `main.rs` concentra 2.465 líneas de dispatch |
| `exo-code`: `parser`, `graph` | AST con oxc para JS/TS; escáner propio para Rust y Python; grafo de imports con caché | Buena, compartida por `localize`, `impact` y `verify` | Las relaciones son entre archivos: `called-by` significa «importado por» |
| `exo-code`: `lsp` | Sesiones LSP reutilizables con TTL de 90 s | Fallback silencioso al AST | Lectura sin límite de tiempo; no hay diagnósticos LSP |
| `exo-code`: `edit_tx`, `verify`, `oracles` | Edición con checkpoint, validación, tests, mutación y falsificación | `tca_batch` las une | Diagnósticos recortados; rollback parcial |
| `exo-core`: `memory`, `trajectories`, `checkpoint` | Lecciones BM25, grafo, macros, checkpoints SHA-256 | Se inyecta en `tca_orient` | Aprende nombres de herramientas, no soluciones |
| `exo-code`: `solve` | Torneo y self-evolve | Usa edición y verificación | Promoción basada en señales débiles |
| `exo-desktop` | UIA, OCR WinRT, captura, entrada, ventanas, portapapeles | Buena, sin procesos externos | Sondeo en lugar de eventos |
| `browser` + `cdp-bridge.mjs` | CDP | Lanza un proceso Node por acción | Sin sesión persistente ni timeout propio |
| `studio3d` + `tca_live_bridge.py` | Blender headless y live | DSL duplicado en dos archivos | Sin undo, sin cancelación, sin vista real del viewport |
| `overlay`, `overlay_sdf` | Orbe con 8 estados | Se activa por nombre de herramienta | No conoce las fases internas |
| `mcp-http-server.mjs` | Puente HTTP con token | Reenvía al binario | La autorización vive en JS como lista de bloqueo |

### 2.2 Defectos confirmados

| ID | Gravedad | Hallazgo | Evidencia |
|---|---|---|---|
| F1 | Crítica | En modo solo lectura, `exo_sys_and_memory` ejecutó un comando y `exo_code_edit_tx` creó un archivo. El guard compara nombres `tca_*`, pero el binario acepta también `exo_*` | [R] `mcp-http-server.mjs`, `WRITE_ONLY_TOOLS`, `isBlockedInReadOnly` |
| F2 | Crítica | `cargo test` con 40 tests correctos y 1 fallo: la respuesta no incluía ni el nombre del test fallido ni el panic. Se toman los **primeros** 1.200 caracteres | [R] `verify.rs`, `run_rust_verify` |
| F3 | Crítica | Batch que solo crea un archivo y falla: `rolledBack:false` y el archivo queda. Batch mixto: `rolledBack:true`, pero el archivo creado también queda | [R] `main.rs`, `run_batch_pipeline`; `edit_tx.rs` excluye los archivos creados del checkpoint |
| F4 | Alta | Con un LSP que no contesta, un `ping` no obtuvo respuesta en 8 s. Durante un comando de 5 s, el `ping` tardó 5.142 ms | [R] `lsp.rs`, `read_lsp_frame`; `mcp_server.rs`, `run_stdio_server` |
| F5 | Alta | `exec` conserva los primeros 6.000 caracteres de stdout sin avisar. En la prueba se perdieron la última línea y también `exitCode`, porque el presupuesto convirtió la respuesta en una vista previa | [R] `oracles.rs`, `run_governed_command`; `governance.rs`, `enforce_json_budget` |
| F6 | Alta | Vitest solo devuelve 12 líneas finales; clippy, los primeros 1.200 caracteres | [C] `verify.rs` |
| F7 | Alta | Si Blender Live acepta la petición y vence el tiempo, se lanza además Blender headless con el mismo script. El original puede seguir ejecutándose | [R] con un socket simulado que no responde; `studio3d.rs`, `try_live_blender_socket` |
| F8 | Alta | En Live, `baseBlend` abre otro archivo sin comprobar cambios sin guardar y `tca_clear_scene` borra toda la escena, sin undo | [C] `tca_live_bridge.py` |
| F9 | Alta | El puerto de Blender acepta Python de cualquier proceso local, sin token | [C] `_server_loop` |
| F10 | Alta | UIA devuelve el primer elemento que coincida por `runtime_id`, `automation_id` **o** nombre. Con controles repetidos puede actuar sobre otro | [C] `uia.rs`, `execute_uia_pattern_win32` |
| F11 | Media | En modo background, `Esc×2` no aborta: se crea un kill switch inactivo. Además, `Focus` y `Open` cuentan como background aunque pueden quitar el foco | [C] `main.rs`, `actions.rs`, `is_background_safe` |
| F12 | Media | Un fallo lógico (`ok:false`) se devuelve con `isError:false` | [R] `mcp_server.rs` |
| F13 | Media | `rust-analyzer.exe` es un proxy de rustup sin el componente instalado. Cada consulta pierde unos 400 ms y acaba en el AST; con LSP desactivado tarda 2 ms | [R] `lsp.rs`, `discover_lsp_server` |
| F14 | Media | El binario instalado se identifica como 3.1.0; el código es 3.2.0 | [R] |

F1 afecta a quien confíe en el modo solo lectura. Con `--allow-write` esas acciones ya están permitidas por diseño. `falsify` y `bench` también evalúan expresiones JavaScript en ese modo, así que «solo lectura» no equivale a «sin ejecución» [C].

### 2.3 Peso de los schemas

El catálogo ocupa **24.456 bytes** (unos 6.100 tokens, a ~4 bytes por token) más 1.030 bytes de instrucciones.

| Herramienta | Bytes | Parámetros |
|---|---:|---:|
| `tca_screen_act` | 4.064 | 33 |
| `tca_solve` | 2.675 | 15 |
| `tca_3d_studio` | 2.490 | 12 |
| `tca_code_verify` | 1.690 | 15 |
| `tca_screen_observe` | 1.636 | 10 |
| `tca_sys_and_memory` | 1.565 | 14 |
| `tca_code_edit_tx` | 1.560 | 5 |
| `tca_browser` | 1.411 | 13 |
| `tca_code_map` | 1.237 | 7 |
| Las otras 9 | 6.109 | 40 |

Solo con filtrar por perfil, sin reescribir nada:

| Perfil | Herramientas | Bytes | Ahorro |
|---|---:|---:|---:|
| `coding` | 12 | 11.479 | 53 % |
| `desktop` | 5 | 9.156 | 63 % |
| `3d` | 5 | 6.323 | 74 % |

Los clientes que cargan herramientas bajo demanda, como Claude Code, ya evitan parte de este coste. El ahorro será mayor en clientes que envían el catálogo completo en cada turno.

### 2.4 Peso y latencia de las respuestas

| Llamada sobre este repositorio | Bytes | Tiempo | Observación |
|---|---:|---:|---|
| `tca_orient` | 2.712 | 33–87 ms | 1.414 bytes son lecciones. En una sesión real incluyó además macros de otro proyecto y tardó 371 ms |
| `localize`, función exacta | 4.914 | 0,5 ms | Mucho contexto para una pregunta puntual |
| `localize "run"` | 5.864 | 0,8 ms | Truncada desde 9.382 |
| `read`, 121 líneas | 5.317 | 0,8 ms | |
| `read`, 350 líneas (máximo anunciado) | 15.018 | 10,6 ms | Se rompe: llega como texto escapado dos veces y cortado |
| `skeleton` de `oracles.rs` | 13.983 | 1,9 ms | |
| `search "ExoError"`, límite 200 | 3.263 | 38 ms | Entrega 25 de 250 resultados y no ofrece cursor |
| `exec`, PowerShell / cmd | 134 / 126 | ~250 / ~25 ms | Un proceso nuevo cada vez |
| UIA, hasta 60 elementos | 5.906 | 576 ms | |

### 2.5 Uso real y round-trips [T]

| Herramienta | Llamadas | Fallos | p50 | p95 |
|---|---:|---:|---:|---:|
| `code_map` | 431 | 3 | 0 ms | 9 ms |
| `sys_and_memory` | 363 | 32 | 510 ms | 27.651 ms |
| `edit_tx` | 124 | 18 | 10 ms | 317 ms |
| `code_verify` | 67 | 21 | 84 ms | 22.028 ms |
| `3d_studio` | 61 | 8 | 2.118 ms | 12.460 ms |
| `ast_rewrite` | 20 | 15 | 3 ms | 378 ms |
| `batch` | 14 | 1 | 107 ms | 21.482 ms |

- `map → map` aparece **343 veces** y `sys → sys` **257**. El ahorro está en leer varios rangos y encadenar comandos en una llamada, no en ganar milisegundos.
- `batch` solo suma 14 llamadas frente a 124 de `edit_tx`: el pipeline compuesto existe, pero apenas se usa.
- No se registran bytes, truncamientos ni errores concretos, por lo que hoy no se puede demostrar ningún ahorro de tokens.

### 2.6 Automejora y Orbe

**Automejora [C]**
- Una «recuperación» guarda que `edit_tx` falló y luego `edit_tx` funcionó. No guarda qué cambió.
- Las macros son listas de nombres sin argumentos. No se pueden ejecutar, pero ocupan contexto.
- En self-evolve, cualquier candidato que pase los tests se promueve si su nicho está vacío o si la suite tardó un 5 % menos. Se mide una sola vez, y la línea base puede incluir la compilación en frío.
- Los candidatos se prueban sobre el árbol de trabajo real.
- El test 3D-1 se da por válido desde un IoU de 0,60, mientras que la guía de la herramienta pide 0,85.

**Orbe [C]**
- El estado se decide antes de ejecutar, según el nombre de la herramienta. Leer, editar, compilar y probar se ven igual (`CodeAst`).
- Dentro de `verify`, `solve` y Blender no se emite ninguna fase.
- Cada proceso MCP crea su propio Orbe. Durante la auditoría había cuatro procesos activos.

## 3. Comparativa externa

| Fuente | Técnica | Decisión | Motivo |
|---|---|---|---|
| Qwen Code | `truncation.ts`: guarda la salida completa en archivo, con vista previa y hash | **Adoptar** | Resuelve F2, F5 y F6 sin inflar el contexto |
| Qwen Code | `priorReadEnforcement.ts`: rechaza editar un archivo que cambió desde su lectura | **Adoptar** | Evita pisar cambios del usuario |
| Qwen Code | `tool-search.ts`: schemas bajo demanda | **Adaptar** | Perfiles más búsqueda, porque no todos los clientes la soportan |
| Qwen Code, Anthropic | Code mode: el modelo escribe un script que llama herramientas | **Adaptar** | Pipeline declarativo primero. Un intérprete añade superficie de ataque. Anthropic informa un 37 % menos de tokens en tareas complejas (dato del proveedor) |
| Trae Agent | `ckg`: índice de funciones, clases y métodos en SQLite | **Adaptar** | Índice de símbolos persistente e incremental |
| Trae Agent | Generar, podar y seleccionar parches | **Aplazar** | Mejora resultados según su artículo, pero multiplica el coste. Solo para tareas difíciles y bajo petición |
| Serena | Edición simbólica, referencias, renombrado y diagnósticos por LSP | **Adoptar** | Ya hay base; faltan robustez y operaciones |
| codebase-memory | Grafo estructural | **Adaptar** | Su artículo informa 10 veces menos tokens, pero calidad del 83 % frente al 92 % de explorar archivos. El grafo localiza; no sustituye leer |
| UI-TARS | Interfaz `Operator` común y flujo de eventos | **Adoptar el patrón** | Un contrato para UIA, CDP y Blender. Se descarta su modelo de visión local por la RAM disponible |
| Agent S3 | Agente de código dentro del control de escritorio; varios intentos y selección | **Parcial** | Preferir código o API antes que clics. Repetir acciones reales en paralelo no es seguro en un único escritorio |
| Skydive (OpenAI) | Vídeo y voz continuos, actuando mientras escucha | **Descartar el núcleo** | Es cerrado y depende del modelo. MCP funciona por turnos |
| Freefall | Solo envía cambios de pantalla, revalida el elemento, actúa en segundo plano, confirma acciones sensibles | **Adoptar** | Todo es replicable en Windows con UIA, WGC y eventos |
| MiniSkydive | Contexto reciente acotado, archivo consultable y cancelación de lo pendiente | **Adaptar** | No requiere entrenar un modelo |
| blender-mcp | `look`: viewport, cámara y varios modos de sombreado | **Adoptar** | Nuestra hoja usa una cámara sintética, no lo que ve el usuario |
| blenderlens-mcp | Undo por llamada, validación de assets y medidas | **Adoptar** | Cubre F8 y la validación geométrica |
| BlenderGym | Pérdida fotométrica, Chamfer y CLIP desde vistas fijas | **Adaptar** | Vistas fijas y Chamfer sí. CLIP exige otro modelo en memoria |
| Darwin Gödel Machine | Evaluación por etapas, archivo de variantes y sandbox | **Adaptar** | Etapas y aislamiento sí; promoción autónoma, no |
| rtk | Filtros de salida por comando | **Adoptar la idea** | Mezcla Apache-2.0 y BUSL-1.1: no se copia código sin revisar su licencia |
| Codex | Formato `apply_patch` con búsqueda tolerante (`seek_sequence`) | **Adoptar** | Apache-2.0. Simulado con nuestros dos últimos bloques: 11–24 % menos bytes que `oldText`/`newText` |

**Por qué Skydive y Freefall se sienten fluidos.** Percepción y acción se solapan, no se reenvía lo que no cambió, las órdenes simples evitan el modelo y cada acción se valida justo antes de ejecutarse. Podemos reproducir todo eso dentro del servidor. No podemos eliminar la espera del LLM entre turnos: hay que reducir turnos con secuencias condicionales. Los datos de Freefall proceden de su mantenedor y, en parte, de una aplicación simulada.

## 4. Arquitectura propuesta

```text
Cliente MCP ── lector ──► planificador ──► carriles
                 │          │               ├ lectura (paralelo)
                 │          │               ├ escritura (uno por workspace)
                 │          │               ├ compilación (uno global)
                 │          │               ├ escritorio (uno global)
                 │          │               └ Blender (uno por sesión)
                 │          ▼
                 │      política ──► confirmación local
                 ▼
      control: ping, cancelación, tools/list

Carriles ──► bus de eventos ──► Orbe │ progreso MCP │ auditoría │ métricas
Carriles ──► almacén de resultados (salida completa, cursor, TTL)
```

Se mantiene Rust sin Tokio: hilos, canales y un único hilo escritor de stdout. Un crate nuevo, `exo-runtime`, contiene planificador, eventos, resultados y trabajos.

**Compatibilidad con MCP 2026-07-28**: esa versión elimina `initialize` y `ping`, exige `server/discover`, lleva la versión y las capacidades en el `_meta` de cada petición y deja obsoleto Sampling. El bucle nuevo atenderá ambas formas: hoy el servidor negocia hasta 2025-11-25 y los clientes actuales deben seguir funcionando. No se usará Sampling. La extensión Tasks se valora al hacer los trabajos largos.

### 4.1 Ingeniería de programación (prioridad central)

**Una llamada para `leer → editar → comprobar tipos → probar`.** Se amplía `tca_batch`; no hace falta otra herramienta:

```json
{
  "read":  [{"file": "src/a.rs", "symbol": "parse"}],
  "edit":  [{"path": "src/a.rs", "symbolName": "parse", "newText": "…", "baseHash": "9f2c…"}],
  "check": ["types", "tests:affected"],
  "onFail": "rollback"
}
```

- **Parada temprana**: sintaxis, tipos, tests afectados y, solo si se pide, suite completa.
- **Diagnóstico estructurado**: `cargo --message-format=json`, reporter JSON de Vitest, JUnit de pytest. Cada error lleva archivo, línea, código, mensaje completo y fragmento. Los errores que ya existían se separan de los nuevos.
- **Transacción real**: diario con archivos creados, modificados y borrados; hash previo; escritura temporal más renombrado; comprobación del rollback. Nunca se informa `rolledBack:true` sin verificarlo.
- **Parche fallido reutilizable**: al revertir se guarda con un `patchId`, para corregirlo sin reenviarlo entero.
- **Lectura múltiple**: varios rangos o símbolos por llamada. Ataca el patrón `map → map`.
- **Formato `apply_patch`** en `tca_code_edit_tx` y `tca_batch`, como alternativa a `oldText`/`newText` y `symbolName`. Pasa por la misma transacción y conserva CRLF/LF. Si el contexto coincide en más de un sitio, se rechaza.

**Localización por capas**: índice de símbolos → AST → LSP → texto. Cada resultado indica qué capa lo produjo y con qué certeza.
- tree-sitter sustituye al escáner propio de Rust y Python; oxc se mantiene para JS/TS.
- LSP con hilo lector, plazo por petición, memoria de servidores que fallan y conversión de símbolo a posición. Hoy `symbol` no se envía al LSP externo.
- Nuevas operaciones: diagnósticos reales, implementaciones, renombrado con vista previa y jerarquía de llamadas.
- rust-analyzer queda como opción, con una sola sesión. El equipo tiene 8 GB y durante la auditoría había unos 800 MB libres; `cargo check` sigue siendo el árbitro.

### 4.2 Ahorro de tokens

**Tres clases de contenido**

| Clase | Ejemplos | Regla |
|---|---|---|
| Crítico | Código pedido, tipos, errores del compilador, tests fallidos, código de salida | Nunca se recorta en silencio. Si no cabe, se pagina |
| Elástico | Coincidencias, árboles, listas | Se limita, siempre con total y cursor |
| Accesorio | Tiempos, digests, rutas repetidas, tests correctos | Solo con `detail:"full"` |

- **Almacén de resultados**: la salida larga se guarda con los secretos eliminados, límite de tamaño y caducidad. La respuesta trae los errores, el final y un identificador para pedir más.
- **Compresión por comando** (git, cargo, Vitest, pytest, tsc, listados), apoyada en ese almacén:
  - Código 0: se quitan las líneas que solo dicen que todo va bien. Los avisos y los tests omitidos se conservan. Un diff pedido nunca se comprime.
  - Otro código: salida estructurada si hay parser. Si no, inicio, final, líneas de error e identificador de la salida completa.
  - Comando compuesto o no reconocido: no se filtra.
- **Ahorro medido**: `trajectories.jsonl` añade `rawBytes` a los `bytesOut` que ya registra. Mide bytes; el ahorro por tarea resuelta solo lo demuestra la evaluación congelada.
- **Texto directo** para código, en vez de JSON escapado.
- **Delta explícito**: el modelo envía `knownHash` y recibe `unchanged` o el diff. El servidor no debe suponer lo que el modelo recuerda, porque el cliente puede haber compactado la conversación.
- **Perfiles** `coding`, `3d`, `desktop` y `full`, elegidos al arrancar con `--profile`. El cambio en caliente usa `tools/list_changed`, con moderación: alterar el catálogo puede invalidar la caché de prompt.
- **Schemas compactos**: descripciones de una frase, sin cifras de marketing, y acciones avanzadas de `screen_act` consultables bajo demanda.
- **`orient` breve**: estado, git y reglas del workspace actual. Sin macros ni datos de otros proyectos.

### 4.3 Acceso local con control

| Capacidad | Hoy | Propuesta |
|---|---|---|
| Terminal | Un proceso por comando, máximo 60 s | Sesiones ConPTY con cursor, entrada y cancelación |
| Tareas largas | Bloquean el servidor | Trabajos en segundo plano con estado y salida incremental |
| Procesos | Solo listar | Iniciar y detener, identificando por PID **y** hora de inicio |
| Archivos | Leer y editar texto | Mover, copiar y borrar a la Papelera, con diario de deshacer |
| Git | Resumen | Diff, log, blame, worktrees y commits estructurados; push siempre confirmado |
| Navegador | Un proceso Node por acción | Sesión CDP persistente, espera por condición, consola y red |
| UIA/OCR | Sondeo de propiedades | `CacheRequest`, eventos UIA y OCR solo de la región que cambió |
| Portapapeles | Leer y escribir | Restaurar el contenido previo tras pegar |
| Servicios | No | Consultar; iniciar y detener con confirmación |

**Política única en Rust, después de resolver alias, denegando lo desconocido:**

| Nivel | Ejemplos | Comportamiento |
|---|---|---|
| R0 Observar | Leer código, listar ventanas | Directo |
| R1 Reversible | Editar con diario | Directo y registrado |
| R2 Ejecutar | Tests, comandos, abrir aplicaciones | Según el workspace |
| R3 Externo | Push, enviar, publicar | Confirmación |
| R4 Destructivo | Borrado definitivo, matar procesos ajenos, servicios | Confirmación con detalle |

- La confirmación se responde en una ventana local. Un argumento del modelo nunca cuenta como permiso.
- Un comando de shell arbitrario no se puede clasificar con total fiabilidad ni revertir siempre. Los comandos no reconocidos se tratan como R2 y las rutas remotas exigen confirmación.
- `Esc×2` aborta en todos los modos.
- Auditoría en JSONL encadenado por hash: petición, decisión, efecto y forma de deshacer.
- **Contenido externo**: tras leer una web, el navegador u OCR, la sesión queda marcada hasta que termina, y todo comando fuera de una lista segura exige confirmación local. No detecta lo que el cliente lea con sus propias herramientas.
- **Lectura web ligera**: HTTP a Markdown en Rust, sin abrir navegador; CDP queda para páginas dinámicas o con sesión. Bloquea direcciones locales y privadas, también tras una redirección. No se activa antes que la marca anterior.
- Windows impide controlar ventanas con más privilegios. No se propone ejecutar todo como administrador.

**Bucle de escritorio**: observar → actuar → esperar un evento → verificar una condición, todo en una llamada. Antes de actuar se comprueba el `runtime_id`; si no coincide y hay más de un candidato, se rechaza.

### 4.4 Blender

**Protocolo live v4**
- Antes de fijarlo, revisión corta del servidor MCP oficial de Blender Lab, si es accesible, para no duplicar sus APIs.
- Token por sesión, mensajes con longitud, `jobId` idempotente, estado y cancelación.
- Nunca se pasa a headless una vez enviado el trabajo. Si vence el plazo se devuelve el `jobId`.
- Antes de cambiar: comprobar cambios sin guardar, copia `.blend` y punto de undo. Si falla el script, restaurar y verificar.
- `bpy` solo admite cambios desde el hilo principal. Un script largo bloquea la interfaz, así que el trabajo se divide en pasos cortos; la cancelación actúa entre pasos.

**Bucle visual**
1. Calibrar referencias frontal, lateral y trasera: escala, centro y puntos anatómicos.
2. Aplicar **un** cambio con intención declarada.
3. Capturar el viewport real fuera de pantalla más vistas ortográficas fijas y zoom de la zona tocada, en sólido, alambre y normales.
4. Medir y comparar con el paso anterior.
5. Aceptar o deshacer.

**Métricas**
- El IoU actual recorta y reescala cada silueta, así que oculta errores de tamaño y posición. Se añade un IoU **sin normalizar**, distancia Chamfer del contorno y error por punto anatómico.
- Malla: simetría, auto-intersecciones, proporción de quads, polos y densidad por zona, además de lo que ya se mide.
- `meshHealthScore: 100` significa malla limpia, no parecido correcto. Se informan por separado.

**Modelado orgánico no destructivo**: modificadores vivos, Multires, shape keys y versiones por colección. Hoy el DSL aplica modificadores y une mallas enseguida. Flujo: proporciones → volúmenes → planos anatómicos → retopología → detalle. La calidad artística final necesita revisión humana; ninguna métrica la garantiza.

El DSL pasa a un único archivo Python compartido por live y headless.

### 4.5 Orbe sincronizado

Un evento tipado, emitido por quien hace el trabajo:

```rust
struct WorkEvent {
    seq: u64, task_id: TaskId, call_id: CallId,
    phase: Phase, label: String,      // sin secretos, máx. 32 caracteres
    progress: Option<(u32, u32)>,     // solo si es real
    anchor: Option<Rect>, ts_ms: u64,
}
```

| Fase | Color | Movimiento | Etiqueta de ejemplo |
|---|---|---|---|
| Orientando | Azul | Respiración lenta | `Orientando` |
| Leyendo código | Cian | Barrido | `Leyendo verify.rs` |
| Editando | Violeta | Pulso por archivo | `Editando 2/3` |
| Compilando | Ámbar | Rotación | `cargo check` |
| Probando | Lima | Arco de progreso | `Tests 18/41` |
| Escritorio / navegador | Turquesa | Viaja al objetivo | `Pulsando Guardar` |
| Blender | Naranja | Deformación orgánica | `Esculpiendo torso` |
| Esperando confirmación | Blanco | Quieto, anillo intermitente | `Requiere tu permiso` |
| Error | Rojo | Sacudida breve | `2 errores de tipos` |
| Completado | Verde | Onda y desvanecido | `Listo` |

- **Un solo Orbe por usuario**: un proceso anfitrión recibe eventos por una named pipe con acceso limitado al usuario. Si hay varias sesiones, muestra la más urgente y un contador.
- Los eventos visuales pueden descartarse; los de error, confirmación y fin, no. El Orbe nunca bloquea una herramienta.
- La etiqueta acompaña siempre al color. Audio opcional y apagado por defecto, y modo de movimiento reducido.
- **Límite**: MCP no informa cuándo el modelo está pensando ni cuándo el cliente pide un permiso propio. «Esperando confirmación» solo refleja nuestras confirmaciones. «Completado» indica el fin de una llamada, o de una tarea si el cliente la declara.

### 4.6 Automejora con garantías

- **Memoria episódica útil**: firma del error, contexto, diferencia entre el intento fallido y el correcto, y verificación.
- **Pista al fallar**: `verify` y `batch` adjuntan como máximo dos episodios verificados y muy similares (firma del error más BM25), con resumen e identificador, en 400 bytes. Sin coincidencia clara, nada.
- **Ciclo de una regla**: candidata → validada → activa → retirada. Se activa tras ayudar en casos independientes y se retira si empeora resultados.
- **Macros**: fuera de `orient` hasta que tengan parámetros y sean ejecutables.
- **Evolución aislada**: worktree propio, evaluadores fuera del repositorio candidato y casos reservados que el candidato no ve.
- **Etapas**: compilar → tests → tareas cortas → suite completa. Línea base en caliente, orden alternado y varias repeticiones.
- **Promoción**: mejora superior al ruido, ninguna regresión crítica y aprobación humana. Se conserva el binario anterior para volver atrás.

### 4.7 Tareas largas con cierre verificado

Una tarea se cierra cuando el motor ejecuta su verificación y pasa, no cuando el modelo dice que ha terminado. Reutiliza `verify`, los checkpoints y el almacén de resultados.

- **`tca_loop`**, solo en el perfil `coding`: `start`, `next`, `verify`, `status` y `abort`. `next` devuelve la tarea pendiente y, si es un reintento, el último fallo.
- **Estado en JSON** con escritura atómica: objetivo, tareas, dependencias, comandos de verificación, intentos y último checkpoint. Sin SQLite.
- **Verificación que no se cumple en vacío**: se exige que se ejecuten tests y que no desaparezca ninguno. Si la tarea añade un test, debe fallar antes del cambio.
- **Tests protegidos**: archivos de test, scripts de verificación y también los tests escritos dentro del código (`#[cfg(test)]` en Rust). Si cambian sin permiso explícito, la verificación se rechaza y se restaura solo lo protegido; el resto del trabajo se conserva.
- **Límites propios**: iteraciones, tiempo y tres fallos seguidos con la misma firma (archivo, código y mensaje, sin números de línea). Al llegar a uno, el loop queda en pausa y decide el usuario.
- **Commits automáticos** apagados por defecto. Nunca hace push.
- **Stop hook de Claude Code**, opcional y sin instalarlo por su cuenta: `totalcontrollerai loop hook-stop`, declarado con `args` para no pasar por Git Bash. Solo actúa en la sesión que inició el loop (`session_id`). La verificación termina antes que el plazo del hook.
- **Lanzador externo** (una sesión nueva del agente por iteración): aplazado. Entra solo si en la evaluación congelada resuelve más tareas o gasta menos que una sesión normal. Necesitaría un worktree y permisos limitados en el propio agente.

**Límite**: se garantiza que el motor no marca `DONE` sin verificar. No se puede garantizar que el cliente siga trabajando, porque el usuario puede interrumpir y Claude Code limita los bloqueos seguidos. Un agente con terminal propia también podría editar los archivos de estado.

## 5. Hoja de ruta

Tamaño: **S**, cambio localizado; **M**, varios módulos; **L**, subsistema nuevo.

### Fase 0: corregir antes de ampliar

| # | Cambio | Archivos | Impacto | Tamaño | Criterio de aceptación |
|---|---|---|---|---|---|
| 0.1 | Autorización en Rust tras resolver alias; HTTP con lista permitida | `exo-core/src/policy.rs` (nuevo), `mcp_server.rs`, `main.rs`, `mcp-http-server.mjs` | Crítico | M | 0 escrituras o ejecuciones en solo lectura con todos los nombres y alias |
| 0.2 | Extraer errores de cargo, clippy, Vitest y pytest | `exo-code/src/diagnostics.rs` (nuevo), `verify.rs`, `solve.rs` | Crítico | M | 100 % de fallos sembrados con nombre, ubicación y mensaje |
| 0.3 | Rollback completo y verificado | `edit_tx.rs`, `checkpoint.rs`, `main.rs` | Crítico | S | Árbol idéntico por hash tras fallar crear, editar o mezclar |
| 0.4 | Plazos en LSP y navegador; recordar servidores rotos | `lsp.rs`, `browser.rs` | Alto | S | Un servidor colgado devuelve error dentro del plazo |
| 0.5 | Sin doble ejecución en Blender; proteger la escena; token | `studio3d.rs`, `tca_live_bridge.py` | Alto | M | Un script se ejecuta una vez como máximo; la escena sin guardar no se pierde |
| 0.6 | Identidad UIA estricta y `Esc×2` en background | `uia.rs`, `main.rs`, `killswitch.rs`, `actions.rs` | Alto | S | 0 acciones sobre controles duplicados equivocados |
| 0.7 | `exec` conserva final y código de salida; `isError` correcto | `oracles.rs`, `governance.rs`, `mcp_server.rs` | Alto | S | El error al final de una salida larga siempre llega |
| 0.8 | Medir bytes, truncamientos, fase y firma del error; versión de binario | `trajectories.rs`, `telemetry.rs`, `scripts/install.ps1` | Medio | S | Informe de línea base reproducible |

**Estado al 2026-12-23: la fase 0 está hecha.** 0.1, 0.2, 0.3 y 0.7 están en el commit `330e126`; 0.4, 0.5, 0.6 y 0.8, en la misma rama.

- **0.4**: 8 s por respuesta del LSP y 45 s por operación del navegador, ajustables. Un LSP que falla se omite durante 10 minutos: la primera consulta tardó 829 ms y las siguientes, 1 ms.
- **0.5**: el script solo se envía tras reconocer al addon y con su token. Una vez enviado no se repite en headless. El trabajo sin guardar se copia antes de tocar la escena. Probado con Blender 5.3.1 sin ventana.
- **0.6**: se actúa solo sobre el control observado. Con cinco botones «Delete» idénticos en una ventana real: 0 pulsaciones equivocadas. `background` ya no admite `focus` ni `open`.
- **0.8**: `benchmarks/baseline-report.mjs` repite las mismas llamadas y comprueba que el resultado coincide. El instalador compara la versión del binario con la del repositorio.
- **Filtro de secretos** (hallazgo del bloque 1): cubre cada texto de la respuesta, también los errores. Se rechaza una edición que escribiría `[REDACTED]` sobre el secreto real.

Sin probar: Blender Live con la ventana abierta, `Esc×2` pulsado físicamente y el cambio de AT-SPI2 en Linux.

### Fases 1 a 6

| Fase | Entrega | Archivos principales | Impacto | Tamaño | Depende de |
|---|---|---|---|---|---|
| 1. Runtime y tokens | Carriles, cancelación, progreso, eventos, almacén de resultados, compresión por comando, perfiles, schemas compactos, compatibilidad con MCP 2026-07-28 | `crates/exo-runtime/` (nuevo), `mcp_server.rs`, `catalog.rs`, `governance.rs`; dividir `main.rs` en `tools/*.rs` | Muy alto | L | 0 |
| 2. Programación | Pipeline ampliado, `apply_patch`, lectura múltiple, `baseHash`, `patchId`, índice de símbolos, tree-sitter, LSP | `pipeline.rs` e `index.rs` (nuevos), `edit_tx.rs`, `parser.rs`, `graph.rs`, `lsp.rs` | Muy alto | L | 1 |
| 2.5. Tareas verificadas | `tca_loop`, tests protegidos, límites, Stop hook opcional | `loop_engine.rs` (nuevo) en `exo-runtime`, `tools/loop_tool.rs` (nuevo), `main.rs` | Alto | M | 1, 2 |
| 3. Orbe | Anfitrión único, 10 fases, etiquetas, audio opcional | `orb_host.rs` (nuevo), `overlay.rs`, `overlay_sdf.rs` | Medio | M | 1 |
| 4. Blender | Protocolo v4, viewport real, multirreferencia, métricas, DSL único | `integrations/blender-addon/tca_dsl.py` y `tca_view.py` (nuevos), `tca_live_bridge.py`, `studio3d.rs` | Alto | L | 0.5, 1 |
| 5. Sistema y escritorio | ConPTY, trabajos, CDP persistente, eventos UIA, política R0–R4, marca de contenido externo, lectura web ligera | `terminal.rs`, `jobs.rs` y `cdp.rs` (nuevos), `uia.rs`, `capture.rs`, `exo-system/src/lib.rs` | Alto | L | 0.1, 1 |
| 6. Automejora | Episodios y pista al fallar, ciclo de reglas, worktree, evaluación por etapas | `memory.rs`, `trajectories.rs`, `solve.rs`, `benchmarks/tasks/` (nuevo) | Medio | M | 0.8, 2 |

**Estado al 2026-12-23: las fases 1 a 6 están implementadas** (versión 4.0.0, sin publicar). Lo que cambió respecto al plan y por qué:

| Tema | Plan | Hecho | Motivo |
|---|---|---|---|
| Runtime | Crate `exo-runtime` | Módulos `lanes.rs`, `calls.rs` y `exo-core/src/task.rs` | Un crate más no aportaba nada |
| Sintaxis | tree-sitter | `syn` para Rust y el Python instalado para `.py` | En este equipo no hay compilador de C; se mantiene Rust puro |
| Escritura | Temporal y renombrar | Escribir, releer y comparar, con checkpoint previo | Conserva permisos y enlaces |
| Navegador | `cdp.rs` | Puente de Node que queda conectado | Reutiliza lo probado, sin cliente WebSocket nuevo |
| Lectura web | Cliente HTTP en Rust | `curl.exe` de Windows con la dirección ya comprobada | Sin dependencias; una página no puede llegar a la red local |
| Eventos UIA | Suscripción | Lectura en caché y comparación cada 80 ms | Más simple y suficiente para `expect` |
| Git, servicios | Herramientas propias | `exec`, que ya condensa la salida, con control de riesgo | Menos catálogo |
| Evolución | Worktree de git | Copia de los archivos | Incluye los cambios sin confirmar y sirve sin git |
| Permisos | Sin definir | Ventana propia, «No» por defecto, 50 s | Funciona con cualquier cliente MCP |
| `tca_loop` | Puede cerrar con commit | Nunca hace commit ni push; reanudar lo decide el usuario | Es una acción que sale del control del motor |
| Macros | Fuera de `orient` hasta ser ejecutables | Solo con `detail: "full"` | Sin cambios |

**Medido el 2026-12-23 en un portátil de 8 GB**

- **Catálogo**: completo, 11.783 B; `coding`, 6.500 B o menos (lo vigila un test).
- **Informe base**: 51.162 B sin tratar, 9.174 B enviados. `orient`, 313 B en un proyecto pequeño y 842 B en este.
- **Pruebas**: 143 tests, los 10 resultados de la suite completa y 9 de 9 tareas cortas (`benchmarks/run-tasks.mjs`). El binario del bloque 1 supera 4 de esas 9; varias miden funciones nuevas, así que no es una comparación neutral.
- **HTTP de solo lectura**: 20 de 20 intentos de escritura bloqueados.
- **Orbe**: visible en 2–4 ms. Una llamada cancelada se detiene en 259 ms y `ping` responde en 0,13 ms (p95) durante un trabajo.
- **Escritorio**: leer una ventana pequeña cuesta 43 ms después de la primera vez (172 ms).

**Fallo encontrado de paso**: en proyectos sin Vitest no se ejecutaba ningún test y la verificación decía que todo iba bien. Ahora se usan Jest o `node --test`, y si no corre ninguno la respuesta lo dice (`tests: "none ran"`).

**Pendiente de probar**: `Esc×2` pulsado físicamente, el código de Linux, el instalador completo, un servidor LSP real, la cancelación por HTTP, el Orbe en pantallas de alta densidad y con movimiento reducido, y la evaluación congelada de 48 tareas con un modelo real. Sin ella no se puede afirmar cuántos tokens se ahorran por tarea resuelta.

**Después, en Linux**: hasta la 4.0.0 el Orbe se dibujaba en memoria pero no se veía, y `Esc×2` no hacía nada. Ahora hay ventana X11 (también por XWayland) y lectura de la tecla; GitHub lo prueba en una pantalla virtual y con un teclado simulado. Falta verlo en un escritorio Linux real.

### Métricas de éxito

| Métrica | Hoy | Objetivo |
|---|---:|---:|
| Catálogo `coding` | 24.456 B (completo) | ≤ 6.500 B (−73 %) |
| `orient` | 2.712 B | ≤ 1.200 B |
| Tokens por tarea resuelta | Sin medir | −40 % sin bajar la tasa de éxito |
| Llamadas por ciclo leer-editar-probar | 3 o más | 1–2 |
| Salida de tests correctos | cargo −87 % a −89 %, pytest −77 %; Vitest 5 ya resume (738 B) | −50 % de bytes, con todos los avisos |
| Salida de un comando que falla | 60 de 60 fallos contados; 12 en la respuesta y el resto por identificador | Todos los errores y un identificador de la salida completa |
| Bytes de edición con `apply_patch` | 0 % | −15 %, sin más parches fallidos |
| Convertir una página de prueba guardada a Markdown | No existe | < 50 ms, sin contar red ni abrir navegador |
| Acción de riesgo tras leer contenido externo | Sin control | 100 % con confirmación local |
| Fallos sembrados con diagnóstico completo | 0 de 1 en la prueba de Rust | 100 % |
| Respuesta a `ping` durante un trabajo | 5.142 ms | p95 < 50 ms |
| Cancelación de un trabajo | No existe | p95 < 500 ms |
| Clientes MCP 2025-11-25 y 2026-07-28 | Solo hasta 2025-11-25 | Ambos superan la misma prueba de llamadas |
| Tareas cerradas sin pasar su verificación | Sin control | 0 en casos sembrados, incluidos tests borrados y filtros sin coincidencias |
| Reanudar un loop tras matar el proceso | No existe | Continúa en la tarea pendiente, sin repetir las cerradas |
| Fallo imposible sembrado | Sin límite | En pausa al tercer fallo igual |
| Respuesta de `tca_loop(next)` | No existe | ≤ 1.000 B |
| Consulta con LSP ausente | ~400 ms | < 10 ms tras el primer intento |
| UIA, ventana media | 576 ms (una medición) | p50 < 150 ms |
| Evento a Orbe visible | Sin medir | p95 < 50 ms |
| Blender: cambio y hoja de vistas | p50 2.118 ms (mezcla de modos) | p50 < 1.000 ms en live con escena de referencia |
| Memoria del servidor en reposo | 9–16 MB por proceso | ≤ 20 MB, sin contar LSP |

**Evaluación congelada**: 30 tareas de código (10 Rust, 10 TypeScript, 10 Python), 10 de escritorio sobre una aplicación de prueba y 8 de Blender. Mismo modelo, mismas instrucciones y al menos 3 repeticiones, comparando v3.2 con cada fase. Los objetivos de tokens y éxito se revisan cuando exista esa línea base.

### Riesgos

| Riesgo | Mitigación |
|---|---|
| Concurrencia introduce carreras | Escrituras en serie por workspace y pruebas de cancelación en cada etapa |
| Recortar demasiado obliga a repetir llamadas | Medir tokens por tarea resuelta, no por respuesta |
| Cada añadido agranda las fases 1 y 2 | Entra solo si mejora la evaluación congelada; si no, se retira |
| Un loop gasta tokens sin avanzar | Límites propios, pausa y comparación con una sesión normal en la evaluación congelada |
| tree-sitter y rust-analyzer aumentan binario y RAM | Medir antes de activar; LSP opcional |
| Renombrar herramientas rompe clientes | Mantener nombres y alias durante toda la v4 |
| El undo de Blender invalida referencias | Volver a resolver objetos por nombre tras cada paso y conservar la copia `.blend` |

## 6. Primer bloque recomendado

Cambios 0.1, 0.2, 0.3 y 0.7, cada uno con el test que hoy falla. Son los que determinan si el LLM puede fiarse de lo que lee, de lo que revierte y de lo que está bloqueado.

**Estado (2026-12-23): implementado e instalado.** Pruebas en `exo-mcp/src/regression_tests.rs`, `exo-core/src/policy.rs`, `exo-core/src/governance.rs` y `exo-code/src/diagnostics.rs`.

## 7. Fuentes

- Qwen Code: [truncation.ts](https://github.com/QwenLM/qwen-code/blob/main/packages/core/src/tools/truncation.ts), [code-mode.ts](https://github.com/QwenLM/qwen-code/blob/main/packages/core/src/tools/code-mode.ts), [tool-search.ts](https://github.com/QwenLM/qwen-code/blob/main/packages/core/src/tools/tool-search.ts), [priorReadEnforcement.ts](https://github.com/QwenLM/qwen-code/blob/main/packages/core/src/tools/priorReadEnforcement.ts)
- Trae Agent: [ckg_tool.py](https://github.com/bytedance/trae-agent/blob/main/trae_agent/tools/ckg_tool.py), [artículo](https://arxiv.org/abs/2507.23370)
- [UI-TARS Desktop](https://github.com/bytedance/UI-TARS-desktop), [Agent S](https://github.com/simular-ai/Agent-S), [artículo de Agent S3](https://arxiv.org/abs/2510.02250)
- [Serena](https://github.com/oraios/serena), [codebase-memory](https://arxiv.org/abs/2603.27277)
- [rtk](https://github.com/rtk-ai/rtk), [Codex `apply-patch`](https://github.com/openai/codex/tree/main/codex-rs/apply-patch)
- Anthropic: [Code execution with MCP](https://www.anthropic.com/engineering/code-execution-with-mcp), [Advanced tool use](https://www.anthropic.com/engineering/advanced-tool-use), [agentes de larga duración](https://www.anthropic.com/engineering/effective-harnesses-for-long-running-agents), [diseño de harness](https://www.anthropic.com/engineering/harness-design-long-running-apps)
- [Cambios de MCP 2026-07-28](https://modelcontextprotocol.io/specification/2026-07-28/changelog), [hooks de Claude Code](https://code.claude.com/docs/en/hooks)
- [Freefall](https://github.com/walidboulanouar/freefall), [Skydive en VentureBeat](https://venturebeat.com/orchestration/openai-unveils-skydive-a-persistent-audio-visual-agent-that-controls-your-entire-computer-by-voice-in-near-realtime), [MiniSkydive](https://arxiv.org/abs/2612.35593)
- [blender-mcp](https://github.com/ahujasid/blender-mcp), [blenderlens-mcp](https://github.com/pzalutski-pixel/blenderlens-mcp), [BlenderGym](https://arxiv.org/abs/2504.01786)
- [Darwin Gödel Machine](https://arxiv.org/abs/2505.22954), [GraphicsCaptureSession](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.graphicscapturesession)

UI-TARS y Agent S se revisaron por su documentación y estructura, no con una lectura completa del código.
