//! Readable status text without game files, font files, or cursor atlas art.
use render_desc::{Compiled, Description, ImageLoader};
use tile_render::{Headless, TileRenderer};
use tile_viewer::host_status::{self, Anchor, Responsiveness};

fn builtin()->Compiled {
    struct NoFiles;
    impl ImageLoader for NoFiles {
        fn load(&self,_:&str,_:&toml::Table)->Result<Vec<tile_render::RgbaImage>,String> {Err("missing game art".into())}
        fn font(&self,_:&str)->Result<Vec<u8>,String> {Err("missing game font".into())}
    }
    Description::parse("[grid]\nlayout=\"orthogonal\"\nstep=[1,1]\n[fonts.game]\nsource=\"missing.ttf\"\n")
        .unwrap().compile_layout(&NoFiles,16).unwrap()
}

#[test]
fn gpu_host_warning_has_readable_ink_with_only_the_embedded_vector_face() {
    let gpu=Headless::new().expect("RADV GPU");
    let compiled=builtin();
    assert!(compiled.font("game").is_none());
    assert!(compiled.font(render_desc::FALLBACK_FONT).is_some());
    let world=compiled.world(1,1,false,false);
    let mut renderer=TileRenderer::new(&gpu.device,wgpu::TextureFormat::Rgba8Unorm, tile_viewer::SHADERS);
    renderer.set_world(&gpu.device,&world);
    for (window,controls,scale) in [((300,200),[0,0,149,54],(2,1)),((900,600),[0,0,224,81],(3,2)),
        ((1600,900),[800,0,298,108],(2,1)),((1600,900),[0,0,596,216],(4,1)),((640,480),[0,0,596,216],(32,1))] {
      for state in [Responsiveness::Busy,Responsiveness::Stuck] {
        let (cameras,commands)=host_status::compose(&compiled,state,Anchor::Beside(controls,scale),window,0.0,0).unwrap();
        assert_eq!(commands.iter().filter(|s|s.text.is_some()).count(),state.text().unwrap().len());
        let backgrounds:Vec<_>=commands.iter().filter(|s|s.text.is_none()).copied().collect();
        renderer.set_markers(&gpu.device,&gpu.queue,&backgrounds);
        let without=gpu.render_views(&mut renderer,&cameras,window,0,[0,0,0,255]);
        renderer.set_markers(&gpu.device,&gpu.queue,&commands);
        let readable=gpu.render_views(&mut renderer,&cameras,window,0,[0,0,0,255]);
        let ink=readable.pixels.iter().zip(&without.pixels).filter(|(a,b)|a!=b).count();
        assert!(ink>200,"{state:?}: {ink} actual GPU glyph pixels, not a background-only group");
        let mut oracle=world.clone();oracle.free.extend(commands);
        let want=tile_render::reference::render_views(&oracle,&tile_render::AtlasBuilder::new(16).finish(),&cameras,window,0,[0,0,0,255]);
        let most=readable.pixels.iter().zip(&want.pixels).flat_map(|(a,b)|a.iter().zip(b).map(|(a,b)|a.abs_diff(*b))).max().unwrap();
        assert!(most<=1,"glyph and painter order reference, maximum channel difference {most}");
        // The original controls rectangle is completely untouched.
        assert!((controls[1]..controls[1]+controls[3]).all(|y|(controls[0]..controls[0]+controls[2]).all(|x|readable.get(x as u32,y as u32)==[0,0,0,255])));
      }
    }
}

#[test]
fn gpu_host_warning_scales_window_anchor_and_hourglass_proportionally() {
    struct NoFiles;
    impl ImageLoader for NoFiles {
        fn load(&self, _: &str, _: &toml::Table) -> Result<Vec<tile_render::RgbaImage>, String> { Err("no art".into()) }
        fn font(&self, _: &str) -> Result<Vec<u8>, String> { Err("missing game font".into()) }
    }
    let gpu = Headless::new().expect("RADV GPU");
    let compiled = Description::parse(r#"
        grid = { layout = "orthogonal", step = [1, 1] }
        [images.hourglass]
        source = "solid:20,20,20,255:46x46"
        [sheets.hourglass]
        image = "hourglass"
        cell = [46, 46]
        anchor = [-23, -23]
        group = "Viewer@loading_cursor_frame"
        [sets."Viewer@loading_cursor/0"]
        frames = ["Viewer@loading_cursor_frame/0"]
    "#).unwrap().compile(&NoFiles, 256).unwrap();
    let world = compiled.world(1, 1, false, false);
    let mut renderer = TileRenderer::new(&gpu.device, wgpu::TextureFormat::Rgba8Unorm, tile_viewer::SHADERS);
    renderer.set_atlas(&gpu.device, &gpu.queue, &compiled.atlas);
    renderer.set_world(&gpu.device, &world);
    for (window, scale, expected_slot) in [((800, 600), (1, 1), 32i32), ((960, 600), (3, 2), 48), ((1920, 1200), (2, 1), 64)] {
        let (cameras, commands) = host_status::compose(&compiled, Responsiveness::Busy, Anchor::Window(scale), window, 0.0, 0).unwrap();
        renderer.set_markers(&gpu.device, &gpu.queue, &commands);
        let actual = gpu.render_views(&mut renderer, &cameras, window, 0, [0, 0, 0, 255]);
        let mut oracle = world.clone();
        oracle.free.extend(commands.clone());
        let want = tile_render::reference::render_views(&oracle, &compiled.atlas, &cameras, window, 0, [0, 0, 0, 255]);
        let most = actual.pixels.iter().zip(&want.pixels).flat_map(|(a, b)| a.iter().zip(b).map(|(a, b)| a.abs_diff(*b))).max().unwrap();
        assert!(most <= 1, "{scale:?}: GPU matches CPU reference within 1 channel unit (got {most})");
        let dark_pixels = actual.pixels.iter().filter(|&&p| p == [20, 20, 20, 255]).count();
        assert_eq!(dark_pixels, (expected_slot * expected_slot) as usize, "{scale:?}: GPU hourglass fills {expected_slot}x{expected_slot}");
    }
}
