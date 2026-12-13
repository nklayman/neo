use neo_ir::{HwType, IrDesign};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Write},
    path::PathBuf,
    process::Command,
};

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn run(
    sv: &[u8],
    sources: &[PathBuf],
    bench: &str,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> io::Result<i32> {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("neo-test-{}-{unique}", std::process::id()));
    fs::create_dir(&path)?;
    let dir = Scratch(path);
    let dut = dir.0.join("dut.sv");
    let program = dir.0.join("test.vvp");
    fs::write(&dut, sv)?;
    let mut compile = Command::new("iverilog");
    compile
        .args(["-g2012", "-s", bench, "-o"])
        .arg(&program)
        .arg(dut);
    for source in sources {
        compile.arg(source.canonicalize()?);
    }
    for command in [&mut compile, Command::new("vvp").arg(&program)] {
        let output = command.output().map_err(|err| {
            io::Error::new(err.kind(), format!("{:?}: {err}", command.get_program()))
        })?;
        stdout.write_all(&output.stdout)?;
        stderr.write_all(&output.stderr)?;
        if !output.status.success() {
            return Ok(output.status.code().unwrap_or(1));
        }
    }
    Ok(0)
}

fn fields(ty: &HwType, path: String, lo: u32, out: &mut Vec<Value>) {
    if ty.width() == 0 {
        return;
    }
    match ty {
        HwType::Struct { fields: fs, .. } => {
            let mut off = lo;
            for f in fs {
                fields(&f.ty, format!("{path}.{}", f.name), off, out);
                off += f.ty.width();
            }
        }
        HwType::Tuple { elements } => {
            let mut off = lo;
            for (i, t) in elements.iter().enumerate() {
                fields(t, format!("{path}.{i}"), off, out);
                off += t.width();
            }
        }
        HwType::Array { element, length } => {
            for i in 0..*length {
                fields(
                    element,
                    format!("{path}[{i}]"),
                    lo + i * element.width(),
                    out,
                )
            }
        }
        HwType::Union {
            tag_width,
            variants,
            ..
        } => {
            if *tag_width > 0 {
                out.push(json!({"path":format!("{path}.tag"),"lo":lo,"width":tag_width}));
            }
            for v in variants {
                if let Some(payload) = &v.payload {
                    fields(payload, format!("{path}.{}", v.name), lo + tag_width, out);
                }
            }
        }
        _ => out.push(json!({"path":path,"lo":lo,"width":ty.width()})),
    }
}

pub(crate) fn layout(design: &IrDesign) -> String {
    let modules = neo_ir::design_module_names(design);
    let mut rows = Vec::new();
    for m in &design.modules {
        let names = neo_sv::emit::signal_names(m);
        for s in m.signals.iter().filter(|s| s.width > 0) {
            let mut leaves = Vec::new();
            fields(&s.hw_type, s.name.clone(), 0, &mut leaves);
            rows.push(json!({"module":modules[&m.id],"signal":names[&s.id],"fields":leaves}));
        }
    }
    serde_json::to_string_pretty(&rows).unwrap() + "\n"
}
