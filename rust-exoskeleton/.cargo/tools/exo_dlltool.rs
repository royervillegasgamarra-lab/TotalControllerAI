//! `exo-dlltool`: Atomic Self-Contained COFF Import Library Generator for `rustc` (`x86_64-pc-windows-gnu`).
//!
//! Replaces `llvm-dlltool.exe` (which ignores `--temp-prefix` and collides `__IMPORT_DESCRIPTOR_<dll>`
//! across multiple `raw-dylib` crates, leaving IAT entries unsnapped and crashing with `0xC0000005`).
//!
//! Generates a valid GNU/COFF `.a`/`.lib` archive containing a single self-contained x86_64 COFF `.o`
//! whose `.idata$2` `IMAGE_IMPORT_DESCRIPTOR` points via crate-local section relocations strictly to its
//! own null-terminated `.idata$4` (ILT), `.idata$5` (IAT), `.idata$6` (Hint/Name), and `.idata$7` (DLL name),
//! plus 6-byte `jmp qword ptr [rip + __imp_<sym>]` thunks in `.text`. Zero global descriptor collisions!

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::exit;

const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
const IMAGE_SCN_CNT_CODE: u32 = 0x0000_0020;
const IMAGE_SCN_CNT_INITIALIZED_DATA: u32 = 0x0000_0040;
const IMAGE_SCN_ALIGN_2BYTES: u32 = 0x0020_0000;
const IMAGE_SCN_ALIGN_4BYTES: u32 = 0x0030_0000;
const IMAGE_SCN_ALIGN_8BYTES: u32 = 0x0040_0000;
const IMAGE_SCN_ALIGN_16BYTES: u32 = 0x0050_0000;
const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
const IMAGE_SCN_MEM_READ: u32 = 0x4000_0000;
const IMAGE_SCN_MEM_WRITE: u32 = 0x8000_0000;

const IMAGE_REL_AMD64_REL32: u16 = 0x0004;
const IMAGE_REL_AMD64_ADDR32NB: u16 = 0x0003;

const IMAGE_SYM_CLASS_EXTERNAL: u8 = 2;
const IMAGE_SYM_CLASS_STATIC: u8 = 3;

#[derive(Debug, Clone)]
struct ExportSpec {
    symbol_name: String,
    export_name: String,
    ordinal: Option<u16>,
    noname: bool,
    is_data: bool,
}

fn parse_def_file(raw: &str, fallback_dll: &str) -> (String, Vec<ExportSpec>) {
    let mut dll_name = fallback_dll.to_string();
    let mut in_exports = false;
    let mut exports = Vec::new();

    for line in raw.lines() {
        let clean = line.split(';').next().unwrap_or("").trim();
        if clean.is_empty() {
            continue;
        }
        let upper = clean.to_ascii_uppercase();
        if upper.starts_with("LIBRARY ") {
            let rest = clean[8..].trim().trim_matches('"');
            if !rest.is_empty() {
                dll_name = rest.to_string();
            }
            continue;
        }
        if upper == "EXPORTS" {
            in_exports = true;
            continue;
        }
        if !in_exports {
            continue;
        }

        // Format variants emitted by rustc:
        //   SymName
        //   SymName = ExportName
        //   SymName == ExportName
        //   SymName @123 NONAME
        //   SymName DATA
        let toks: Vec<&str> = clean.split_whitespace().collect();
        if toks.is_empty() {
            continue;
        }

        let mut sym_name = toks[0].trim_matches('"').to_string();
        let mut exp_name = sym_name.clone();
        let mut ordinal = None;
        let mut noname = false;
        let mut is_data = false;

        let mut idx = 1;
        while idx < toks.len() {
            let t = toks[idx];
            if (t == "=" || t == "==") && idx + 1 < toks.len() {
                exp_name = toks[idx + 1].trim_matches('"').to_string();
                idx += 2;
            } else if let Some(ord_str) = t.strip_prefix('@') {
                if let Ok(o) = ord_str.parse::<u16>() {
                    ordinal = Some(o);
                }
                idx += 1;
            } else if t.eq_ignore_ascii_case("NONAME") {
                noname = true;
                idx += 1;
            } else if t.eq_ignore_ascii_case("DATA") {
                is_data = true;
                idx += 1;
            } else {
                idx += 1;
            }
        }

        if let Some((lhs, rhs)) = sym_name.split_once('=') {
            let l = lhs.trim().trim_matches('"').to_string();
            let r = rhs.trim_start_matches('=').trim().trim_matches('"').to_string();
            if !l.is_empty() && !r.is_empty() {
                sym_name = l;
                exp_name = r;
            }
        }

        exports.push(ExportSpec {
            symbol_name: sym_name,
            export_name: exp_name,
            ordinal,
            noname,
            is_data,
        });
    }

    (dll_name, exports)
}

#[derive(Clone)]
struct CoffReloc {
    virtual_address: u32,
    symbol_table_index: u32,
    reloc_type: u16,
}

struct CoffSection {
    name: [u8; 8],
    characteristics: u32,
    data: Vec<u8>,
    relocs: Vec<CoffReloc>,
}

struct CoffSymbol {
    name: String,
    value: u32,
    section_number: i16, // 1-based
    sym_type: u16,
    storage_class: u8,
}

fn sec_name(s: &str) -> [u8; 8] {
    let mut b = [0u8; 8];
    let bytes = s.as_bytes();
    let len = bytes.len().min(8);
    b[..len].copy_from_slice(&bytes[..len]);
    b
}

fn push_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn push_i16(out: &mut Vec<u8>, v: i16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn build_atomic_import_coff(dll_name: &str, exports: &[ExportSpec]) -> Vec<u8> {
    // Sections (1-based indices):
    // 1: .text     (6-byte jmp thunks for non-data symbols)
    // 2: .idata$2  (20-byte IMAGE_IMPORT_DESCRIPTOR)
    // 3: .idata$4  ((N+1)*8 ILT + null terminator)
    // 4: .idata$5  ((N+1)*8 IAT + null terminator)
    // 5: .idata$6  (Hint/Name entries)
    // 6: .idata$7  (DLL ASCII name + NUL)

    let mut symbols: Vec<CoffSymbol> = vec![
        CoffSymbol { name: ".text".into(), value: 0, section_number: 1, sym_type: 0, storage_class: IMAGE_SYM_CLASS_STATIC },
        CoffSymbol { name: ".idata$2".into(), value: 0, section_number: 2, sym_type: 0, storage_class: IMAGE_SYM_CLASS_STATIC },
        CoffSymbol { name: ".idata$4".into(), value: 0, section_number: 3, sym_type: 0, storage_class: IMAGE_SYM_CLASS_STATIC },
        CoffSymbol { name: ".idata$5".into(), value: 0, section_number: 4, sym_type: 0, storage_class: IMAGE_SYM_CLASS_STATIC },
        CoffSymbol { name: ".idata$6".into(), value: 0, section_number: 5, sym_type: 0, storage_class: IMAGE_SYM_CLASS_STATIC },
        CoffSymbol { name: ".idata$7".into(), value: 0, section_number: 6, sym_type: 0, storage_class: IMAGE_SYM_CLASS_STATIC },
    ];
    // Static section symbol indices (0-based):
    // 0=.text, 1=.idata$2, 2=.idata$4, 3=.idata$5, 4=.idata$6, 5=.idata$7

    let n = exports.len();
    let mut text_data = Vec::with_capacity(n * 8);
    let mut text_relocs = Vec::with_capacity(n);

    let mut ilt_data = vec![0u8; (n + 1) * 8];
    let mut ilt_relocs = Vec::with_capacity(n);

    let mut iat_data = vec![0u8; (n + 1) * 8];
    let mut iat_relocs = Vec::with_capacity(n);

    let mut hint_name_data: Vec<u8> = Vec::with_capacity(n * 24);

    for (i, exp) in exports.iter().enumerate() {
        let slot_off = (i * 8) as u32;

        if exp.noname
            && let Some(ord) = exp.ordinal
        {
            let ord_flag: u64 = 0x8000_0000_0000_0000u64 | (ord as u64);
            ilt_data[(i * 8)..((i + 1) * 8)].copy_from_slice(&ord_flag.to_le_bytes());
            iat_data[(i * 8)..((i + 1) * 8)].copy_from_slice(&ord_flag.to_le_bytes());
        } else {
            if hint_name_data.len() % 2 != 0 {
                hint_name_data.push(0);
            }
            let hn_offset = hint_name_data.len() as u32;
            push_u16(&mut hint_name_data, exp.ordinal.unwrap_or(0));
            hint_name_data.extend_from_slice(exp.export_name.as_bytes());
            hint_name_data.push(0);
            if hint_name_data.len() % 2 != 0 {
                hint_name_data.push(0);
            }

            // Write 32-bit addend `hn_offset` directly into ILT & IAT slot; ADDR32NB relocation adds RVA(.idata$6)!
            ilt_data[(i * 8)..(i * 8 + 4)].copy_from_slice(&hn_offset.to_le_bytes());
            iat_data[(i * 8)..(i * 8 + 4)].copy_from_slice(&hn_offset.to_le_bytes());

            ilt_relocs.push(CoffReloc {
                virtual_address: slot_off,
                symbol_table_index: 4, // .idata$6
                reloc_type: IMAGE_REL_AMD64_ADDR32NB,
            });
            iat_relocs.push(CoffReloc {
                virtual_address: slot_off,
                symbol_table_index: 4, // .idata$6
                reloc_type: IMAGE_REL_AMD64_ADDR32NB,
            });
        }

        // External `__imp_<symbol>` pointing into `.idata$5` at `slot_off`
        let imp_sym_idx = symbols.len() as u32;
        symbols.push(CoffSymbol {
            name: format!("__imp_{}", exp.symbol_name),
            value: slot_off,
            section_number: 4, // .idata$5
            sym_type: 0,
            storage_class: IMAGE_SYM_CLASS_EXTERNAL,
        });

        if !exp.is_data {
            let thunk_off = text_data.len() as u32;
            // `jmp qword ptr [rip + 0]` -> FF 25 00 00 00 00, padded to 8 bytes with 90 90 (nop; nop)
            text_data.extend_from_slice(&[0xFF, 0x25, 0x00, 0x00, 0x00, 0x00, 0x90, 0x90]);
            text_relocs.push(CoffReloc {
                virtual_address: thunk_off + 2,
                symbol_table_index: imp_sym_idx,
                reloc_type: IMAGE_REL_AMD64_REL32,
            });

            symbols.push(CoffSymbol {
                name: exp.symbol_name.clone(),
                value: thunk_off,
                section_number: 1, // .text
                sym_type: 0x20,    // DT_FUNCTION
                storage_class: IMAGE_SYM_CLASS_EXTERNAL,
            });
        }
    }

    // `.idata$2`: 20-byte IMAGE_IMPORT_DESCRIPTOR
    let idata2_data = vec![0u8; 20];
    let idata2_relocs = vec![
        CoffReloc {
            virtual_address: 0,    // OriginalFirstThunk -> .idata$4
            symbol_table_index: 2,
            reloc_type: IMAGE_REL_AMD64_ADDR32NB,
        },
        CoffReloc {
            virtual_address: 12,   // Name -> .idata$7
            symbol_table_index: 5,
            reloc_type: IMAGE_REL_AMD64_ADDR32NB,
        },
        CoffReloc {
            virtual_address: 16,   // FirstThunk -> .idata$5
            symbol_table_index: 3,
            reloc_type: IMAGE_REL_AMD64_ADDR32NB,
        },
    ];

    let mut dll_bytes = dll_name.as_bytes().to_vec();
    dll_bytes.push(0);
    if dll_bytes.len() % 2 != 0 {
        dll_bytes.push(0);
    }

    let sections = vec![
        CoffSection {
            name: sec_name(".text"),
            characteristics: IMAGE_SCN_CNT_CODE | IMAGE_SCN_ALIGN_16BYTES | IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ,
            data: text_data,
            relocs: text_relocs,
        },
        CoffSection {
            name: sec_name(".idata$2"),
            characteristics: IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_ALIGN_4BYTES | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE,
            data: idata2_data,
            relocs: idata2_relocs,
        },
        CoffSection {
            name: sec_name(".idata$4"),
            characteristics: IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_ALIGN_8BYTES | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE,
            data: ilt_data,
            relocs: ilt_relocs,
        },
        CoffSection {
            name: sec_name(".idata$5"),
            characteristics: IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_ALIGN_8BYTES | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE,
            data: iat_data,
            relocs: iat_relocs,
        },
        CoffSection {
            name: sec_name(".idata$6"),
            characteristics: IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_ALIGN_2BYTES | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE,
            data: hint_name_data,
            relocs: Vec::new(),
        },
        CoffSection {
            name: sec_name(".idata$7"),
            characteristics: IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_ALIGN_2BYTES | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE,
            data: dll_bytes,
            relocs: Vec::new(),
        },
    ];

    // Compute COFF layout offsets
    let header_size = 20 + sections.len() * 40;
    let mut cursor = header_size;
    let mut sec_data_ptrs = Vec::with_capacity(sections.len());
    let mut sec_reloc_ptrs = Vec::with_capacity(sections.len());

    for s in &sections {
        if s.data.is_empty() {
            sec_data_ptrs.push(0u32);
        } else {
            sec_data_ptrs.push(cursor as u32);
            cursor += s.data.len();
        }
        if s.relocs.is_empty() {
            sec_reloc_ptrs.push(0u32);
        } else {
            sec_reloc_ptrs.push(cursor as u32);
            cursor += s.relocs.len() * 10;
        }
    }

    let symtab_ptr = cursor as u32;
    let mut strtab: Vec<u8> = vec![0, 0, 0, 0]; // 4-byte length prefix filled at end
    let mut sym_bytes: Vec<u8> = Vec::with_capacity(symbols.len() * 18);

    for sym in &symbols {
        if sym.name.len() <= 8 {
            let mut inline = [0u8; 8];
            inline[..sym.name.len()].copy_from_slice(sym.name.as_bytes());
            sym_bytes.extend_from_slice(&inline);
        } else {
            let str_off = strtab.len() as u32;
            strtab.extend_from_slice(sym.name.as_bytes());
            strtab.push(0);
            push_u32(&mut sym_bytes, 0);
            push_u32(&mut sym_bytes, str_off);
        }
        push_u32(&mut sym_bytes, sym.value);
        push_i16(&mut sym_bytes, sym.section_number);
        push_u16(&mut sym_bytes, sym.sym_type);
        sym_bytes.push(sym.storage_class);
        sym_bytes.push(0); // NumberOfAuxSymbols
    }

    let strtab_len = strtab.len() as u32;
    strtab[..4].copy_from_slice(&strtab_len.to_le_bytes());

    let mut out = Vec::with_capacity(cursor + sym_bytes.len() + strtab.len());
    // COFF File Header (20 bytes)
    push_u16(&mut out, IMAGE_FILE_MACHINE_AMD64);
    push_u16(&mut out, sections.len() as u16);
    push_u32(&mut out, 0); // TimeDateStamp
    push_u32(&mut out, symtab_ptr);
    push_u32(&mut out, symbols.len() as u32);
    push_u16(&mut out, 0); // SizeOfOptionalHeader
    push_u16(&mut out, 0); // Characteristics

    // Section Headers (40 bytes each)
    for (idx, s) in sections.iter().enumerate() {
        out.extend_from_slice(&s.name);
        push_u32(&mut out, 0); // VirtualSize
        push_u32(&mut out, 0); // VirtualAddress
        push_u32(&mut out, s.data.len() as u32);
        push_u32(&mut out, sec_data_ptrs[idx]);
        push_u32(&mut out, sec_reloc_ptrs[idx]);
        push_u32(&mut out, 0); // PointerToLinenumbers
        push_u16(&mut out, s.relocs.len() as u16);
        push_u16(&mut out, 0); // NumberOfLinenumbers
        push_u32(&mut out, s.characteristics);
    }

    // Section Data & Relocations
    for s in &sections {
        out.extend_from_slice(&s.data);
        for r in &s.relocs {
            push_u32(&mut out, r.virtual_address);
            push_u32(&mut out, r.symbol_table_index);
            push_u16(&mut out, r.reloc_type);
        }
    }

    out.extend_from_slice(&sym_bytes);
    out.extend_from_slice(&strtab);
    out
}

fn wrap_per_symbol_gnu_ar_archive(dll_name: &str, exports: &[ExportSpec]) -> Vec<u8> {
    // Emit ONE self-contained COFF `.o` member per exported symbol so the linker dead-strips
    // unreferenced Win11-only APIs (e.g. `GetTempPath2W`, `BuildIoRingFlushFile` in `windows-sys`)
    // instead of pulling 300 unused imports into Windows 10 binaries (`STATUS_ENTRYPOINT_NOT_FOUND`).
    let objs: Vec<Vec<u8>> = exports
        .iter()
        .map(|exp| build_atomic_import_coff(dll_name, std::slice::from_ref(exp)))
        .collect();

    // Symbol index entries: `(symbol_name, member_idx)`
    let mut sym_entries: Vec<(String, usize)> = Vec::with_capacity(exports.len() * 2);
    for (idx, e) in exports.iter().enumerate() {
        sym_entries.push((format!("__imp_{}", e.symbol_name), idx));
        if !e.is_data {
            sym_entries.push((e.symbol_name.clone(), idx));
        }
    }

    let mut symtab_strings = Vec::new();
    for (s, _) in &sym_entries {
        symtab_strings.extend_from_slice(s.as_bytes());
        symtab_strings.push(0);
    }

    let symtab_body_len = 4 + sym_entries.len() * 4 + symtab_strings.len();
    let symtab_pad = symtab_body_len % 2;
    let first_member_offset = 8 + 60 + symtab_body_len + symtab_pad;

    let mut member_offsets = Vec::with_capacity(objs.len());
    let mut running_off = first_member_offset;
    for obj in &objs {
        member_offsets.push(running_off as u32);
        running_off += 60 + obj.len() + (obj.len() % 2);
    }

    let mut symtab_body = Vec::with_capacity(symtab_body_len);
    symtab_body.extend_from_slice(&(sym_entries.len() as u32).to_be_bytes());
    for (_, m_idx) in &sym_entries {
        symtab_body.extend_from_slice(&member_offsets[*m_idx].to_be_bytes());
    }
    symtab_body.extend_from_slice(&symtab_strings);

    let mut ar = Vec::with_capacity(running_off);
    ar.extend_from_slice(b"!<arch>\n");

    let write_ar_hdr = |buf: &mut Vec<u8>, name: &str, size: usize| {
        let mut h = [b' '; 60];
        let nb = name.as_bytes();
        let nlen = nb.len().min(16);
        h[..nlen].copy_from_slice(&nb[..nlen]);
        h[16..28].copy_from_slice(b"0           ");
        h[28..34].copy_from_slice(b"0     ");
        h[34..40].copy_from_slice(b"0     ");
        h[40..48].copy_from_slice(b"100644  ");
        let sz_s = format!("{size}");
        h[48..(48 + sz_s.len())].copy_from_slice(sz_s.as_bytes());
        h[58] = b'`';
        h[59] = b'\n';
        buf.extend_from_slice(&h);
    };

    write_ar_hdr(&mut ar, "/", symtab_body.len());
    ar.extend_from_slice(&symtab_body);
    if symtab_pad != 0 {
        ar.push(b'\n');
    }

    for (idx, obj_bytes) in objs.iter().enumerate() {
        let short_member = format!("s{idx:05}.o/");
        write_ar_hdr(&mut ar, &short_member, obj_bytes.len());
        ar.extend_from_slice(obj_bytes);
        if obj_bytes.len() % 2 != 0 {
            ar.push(b'\n');
        }
    }
    ar
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut def_path: Option<PathBuf> = None;
    let mut dll_name = String::from("unknown.dll");
    let mut out_lib: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-d" | "--input-def" if i + 1 < args.len() => {
                def_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "-D" | "--dllname" if i + 1 < args.len() => {
                dll_name = args[i + 1].clone();
                i += 2;
            }
            "-l" | "--output-lib" if i + 1 < args.len() => {
                out_lib = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "-t" | "--temp-prefix" if i + 1 < args.len() => {
                i += 2;
            }
            _ => {
                i += 1;
            }
        }
    }

    let Some(def_file) = def_path else {
        eprintln!("exo-dlltool: missing -d <input.def>");
        exit(1);
    };
    let Some(lib_file) = out_lib else {
        eprintln!("exo-dlltool: missing -l <output.lib>");
        exit(1);
    };

    let raw_def = fs::read_to_string(&def_file).unwrap_or_else(|e| {
        eprintln!("exo-dlltool: failed reading {}: {e}", def_file.display());
        exit(1);
    });

    let (resolved_dll, exports) = parse_def_file(&raw_def, &dll_name);
    let archive = wrap_per_symbol_gnu_ar_archive(&resolved_dll, &exports);

    if let Some(parent) = lib_file.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Err(e) = fs::write(&lib_file, archive) {
        eprintln!("exo-dlltool: failed writing {}: {e}", lib_file.display());
        exit(1);
    }
}
