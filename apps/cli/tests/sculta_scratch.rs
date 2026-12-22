//! Scratch capability probes: how far does Sculta-Pipe actually go?
//! Each probe runs the real tool surface and prints [OK]/[ERR] — this maps
//! the language's expressive ceiling (for earth models, mechanisms, etc).
//! Run: cargo test -p cli --test sculta_scratch -- --test-threads=1 --nocapture

use chatx_agent::tools::Tool as _;
use serde_json::json;

fn eval(code: &str) -> Result<serde_json::Value, String> {
    cli::capabilities::sculta::reset_scene();
    cli::capabilities::sculta::Sculta::new().execute(json!({"action": "eval", "code": code}))
}

fn probe(name: &str, code: &str) {
    match eval(code) {
        Ok(v) => {
            let nparts = v["parts"].as_object().map(|o| o.len()).unwrap_or(0);
            let diff = v["diff"].as_str().unwrap_or("");
            println!("[OK ] {name}: parts={nparts} diff={}", diff.chars().take(46).collect::<String>());
        }
        Err(e) => println!("[ERR] {name}: {}", e.chars().take(130).collect::<String>()),
    }
}

#[test]
fn probe_list_and_pipe_forms() {
    // Bare list assignment gave parts=0; piping gave parts=1. Map both.
    let mer = "tube([(cos(i*5*pi/180)*cos(j*30*pi/180), cos(i*5*pi/180)*sin(j*30*pi/180), sin(i*5*pi/180)) for i in range(0, 19)], r=0.006)";
    probe("nested-list-bare", &format!("g = [{mer} for j in range(6)]"));
    probe("nested-list-piped-mat", &format!("g = [{mer} for j in range(6)]\ng | mat(\"m\")"));
    probe("nested-list-piped-shell", &format!("g = [{mer} for j in range(6)]\ng | shell(0.002)"));
}

#[test]
fn probe_earth_composite() {
    // sphere + meridian grid + parallels, separate parts
    let code = "earth = sphere(1, segs=48, rings=24)\n\
        lon1 = tube([(cos(i*5*pi/180), 0, sin(i*5*pi/180)) for i in range(0, 19)], r=0.006)\n\
        lon2 = tube([(0, cos(i*5*pi/180), sin(i*5*pi/180)) for i in range(0, 19)], r=0.006)\n\
        lat1 = tube([(cos(i*10*pi/180), sin(i*10*pi/180), 0.7071) for i in range(0, 37)], r=0.006)\n";
    probe("earth-pieces", code);
}

#[test]
fn probe_deform() {
    probe("deform-bend", "b = box(1, 1, 4) | deform(\"bend\", axis=x, angle=90)");
    probe("deform-twist", "b = box(1, 1, 4) | deform(\"twist\", axis=z, angle=180)");
    probe("deform-taper", "b = box(2, 2, 2) | deform(\"taper\", axis=z, factor=0.5)");
    probe("deform-lattice", "b = box(1, 1, 1) | deform(\"lattice\", corners=[(0,0,0),(1,0,0),(0,1,0),(1,1,0),(0,0,1),(1,0,1),(0,1,1),(1,1,1)])");
}

#[test]
fn probe_curves() {
    probe("bezier-points", "p = bezier([(0,0,0), (1,1,0), (2,0,0)], segs=24)");
    probe("bezier-to-tube", "p = bezier([(0,0,0), (1,1,0), (2,0,0)], segs=24)\nt = tube(p, r=0.05)");
    probe("nurbs-to-tube", "n = nurbs([(0,0,0), (1,1,0), (2,0,0)], segs=24)\nt = tube(n, r=0.05)");
    // sweep profile2d must be a list of (a,b) pairs, not a mesh.
    probe("sweep-pairs-path", "s = sweep([(0,0),(0.2,0),(0.2,0.2),(0,0.2)], bezier([(0,0,0),(1,1,0),(2,0,0)], segs=24))");
}

#[test]
fn probe_mechanical() {
    probe("gear", "g = gear(z=12, m=0.5, h=1)");
    // pattern_linear/array/radial read the mesh from the PIPE; step is a 3-tuple.
    probe("pattern-linear", "b = box(1,1,1)\np = b | pattern_linear(4, (2,0,0))");
    probe("array-form", "b = box(1,1,1)\nr = b | array(3, (2,0,0))");
    probe("radial-form", "g = gear(z=12, m=0.5, h=1)\nr = g | radial(6, r=3)");
    // thread(r_minor, r_major, pitch, turns) — r_minor < r_major required.
    probe("thread-bolt", "t = thread(0.4, 0.5, 0.2, 10)");
}

#[test]
fn probe_text() {
    probe("text3d-ascii", "t = text3d(\"CHATX\", height=0.4, depth=0.15)");
    probe("text3d-cjk", "t = text3d(\"地球\", height=0.4, depth=0.15)");
}

#[test]
fn probe_shell_loft_extrude() {
    probe("shell-box", "b = box(2, 2, 2) | shell(0.08)");
    probe("shell-sphere-flat", "s = sphere(1) | shell(0.08, open_top=false)");
    probe("loft-two-sections", "l = loft([(0, [(0,0),(1,0),(1,1),(0,1)]), (1, [(0,0),(0.5,0),(0.5,0.5),(0,0.5)])])");
    probe("extrude2d-holes", "p = extrude2d([(0,0),(2,0),(2,2),(0,2)], 0, 0.5, holes=[[(0.5,0.5),(1,0.5),(1,1),(0.5,1)]])");
}

#[test]
fn demo_earth_grid_export() {
    // Full earth lat/lon wireframe: sphere + 6 meridians + 5 parallels,
    // exported to ~/chatx-3d-test/ (GLB scene + quad-view PNG) — a tangible
    // proof of what the capability map above allows.
    cli::capabilities::sculta::reset_scene();
    let code = "\
earth = sphere(1, segs=48, rings=24)
grid = [tube([(cos((i-18)*5*pi/180)*cos(j*30*pi/180), cos((i-18)*5*pi/180)*sin(j*30*pi/180), sin((i-18)*5*pi/180)) for i in range(0, 37)], r=0.006) for j in range(0, 6)]
grid = grid | mat(\"grid\")
eq = tube([(cos(i*10*pi/180), sin(i*10*pi/180), 0) for i in range(0, 37)], r=0.006)
tr30 = tube([(cos(i*10*pi/180)*0.866, sin(i*10*pi/180)*0.866, 0.5) for i in range(0, 37)], r=0.006)
tr60 = tube([(cos(i*10*pi/180)*0.5, sin(i*10*pi/180)*0.5, 0.866) for i in range(0, 37)], r=0.006)
br30 = tube([(cos(i*10*pi/180)*0.866, sin(i*10*pi/180)*0.866, -0.5) for i in range(0, 37)], r=0.006)
br60 = tube([(cos(i*10*pi/180)*0.5, sin(i*10*pi/180)*0.5, -0.866) for i in range(0, 37)], r=0.006)";
    let v = eval(code).expect("earth grid build");
    let nparts = v["parts"].as_object().map(|o| o.len()).unwrap_or(0);
    println!("[DEMO] earth grid built: parts={nparts}");
    let dir = std::path::PathBuf::from(std::env::var("HOME").unwrap()).join("chatx-3d-test");
    std::fs::create_dir_all(&dir).unwrap();
    let tool = cli::capabilities::sculta::Sculta::new();
    let r = tool.execute(json!({
        "action": "export",
        "paths": [dir.join("earth-grid.glb").display().to_string(),
                  dir.join("earth-grid.png").display().to_string()],
        "scene": true, "size": 512, "view": "quad"
    }));
    match r {
        Ok(v) => println!("[DEMO] export: {}", v["results"].as_str().unwrap_or(&v.to_string())),
        Err(e) => println!("[DEMO] export ERR: {e}"),
    }
    cli::capabilities::sculta::reset_scene();
}

#[test]
fn probe_booleans_and_misc() {
    probe("sphere-cut-cyl", "s = sphere(1) | cut(cyl(0.3, 2))");
    probe("mirror-array", "b = box(1,1,1) | mirror(x)");
    probe("units-mm", "units(\"mm\")\nb = box(100, 100, 100)");
    // vcolor color-format variants (the tuple form errored — find the accepted one).
    probe("vcolor-tuple", "s = sphere(1) | vcolor(color=(0.2,0.4,0.8))");
    probe("vcolor-list", "s = sphere(1) | vcolor(color=[0.2,0.4,0.8])");
    probe("vcolor-int", "s = sphere(1) | vcolor(color=(51,102,204))");
    probe("arc-tube-meridian", "m = arc_tube(center=(0,0,0), rx=1, rz=1, start=0, end=180, r=0.008)");
    probe("mesh-plus-operator", "g = sphere(1) + sphere(1)");
    probe("list-plus-list", "g = [sphere(1)] + [sphere(1)]");
}
