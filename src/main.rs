use bevy::app::ScheduleRunnerPlugin;
use bevy::image::TextureFormatPixelInfo;
use bevy::prelude::*;
use bevy::window::ExitCondition;
use bevy::{
    camera::RenderTarget,
    render::{
        Extract, Render, RenderApp, RenderSystems,
        render_asset::RenderAssets,
        render_graph::{self, NodeRunError, RenderGraph, RenderGraphContext, RenderLabel},
        render_resource::{
            Buffer, BufferDescriptor, BufferUsages, CommandEncoderDescriptor, Extent3d, MapMode,
            PollType, TexelCopyBufferInfo, TexelCopyBufferLayout, TextureFormat, TextureUsages,
        },
        renderer::{RenderContext, RenderDevice, RenderQueue},
    },
};
#[cfg(feature = "window")]
use bevy_egui::{
    EguiGlobalSettings, EguiPlugin, EguiStartupSet, EguiTextureHandle, EguiUserTextures,
    PrimaryEguiContext,
    egui::{self},
};
#[cfg(feature = "window")]
use bevy_inspector_egui::inspector_egui_impls::InspectorEguiImpl;
#[cfg(feature = "window")]
use bevy_inspector_egui::{
    inspector_egui_impls::InspectorPrimitive, reflect_inspector::InspectorUi,
};
#[cfg(feature = "window")]
use bevy_panorbit_camera::{PanOrbitCamera, PanOrbitCameraPlugin};
use crossbeam::channel::{Receiver, Sender};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

// Example based on bevy examples headless_renderer:
// https://github.com/bevyengine/bevy/blob/release-0.17.3/examples/app/headless_renderer.rs

#[derive(Resource, Deref)]
struct MainWorldReceiver(Receiver<(Entity, Vec<u8>)>);

/// This will send asynchronously any data to the main world
#[derive(Resource, Deref)]
struct RenderWorldSender(Sender<(Entity, Vec<u8>)>);

#[cfg(feature = "window")]
#[derive(Default, Resource)]
pub struct CameraInspectorState {
    pub fullscreen: Option<egui::Id>,
}

#[derive(Component, Reflect)]
#[reflect(Component)]
struct CameraSensor {
    resolution: UVec2,

    #[allow(unused)]
    #[reflect(ignore)]
    render_target_image: Handle<Image>,

    #[reflect(ignore)]
    cpu_image: Handle<Image>,
}

/// `ImageCopier` aggregator in `RenderWorld`
#[derive(Clone, Default, Resource, Deref, DerefMut)]
struct ImageCopiers(pub Vec<(Entity, ImageCopier)>);

/// Used by `ImageCopyDriver` for copying from render target to buffer
#[derive(Clone, Component)]
struct ImageCopier {
    buffer: Buffer,
    enabled: Arc<AtomicBool>,
    src_image: Handle<Image>,
}

#[derive(Component)]
struct MovableCube;

#[derive(Component)]
enum CubeControl {
    Wasd,   // First cube
    Arrows, // Second cube
}

fn main() {
    let mut app = App::new();

    let mut defaults = DefaultPlugins.set(ImagePlugin::default_nearest());

    #[cfg(not(feature = "window"))]
    {
        defaults = defaults // replaces the bevy_winit app runner and so a window is never created.
            .set(WindowPlugin {
                primary_window: None,
                // Don’t automatically exit due to having no windows.
                // Instead, the code in `update()` will explicitly produce an `AppExit` event.
                exit_condition: ExitCondition::DontExit,
                ..default()
            });

        // ScheduleRunnerPlugin provides an alternative to the default bevy_winit app runner, which
        // manages the loop without creating a window.
        app.add_plugins(ScheduleRunnerPlugin::run_loop(
            // Run 60 times per second.
            Duration::from_secs_f64(1.0 / 60.0),
        ));
    }

    app.add_plugins(defaults);

    #[cfg(feature = "window")]
    {
        app.add_plugins(EguiPlugin::default());
        app.add_plugins(PanOrbitCameraPlugin); // adds orbit camera controls
        app.add_systems(PreStartup, setup.before(EguiStartupSet::InitContexts));
        app.add_systems(Update, move_cube_system);
        app.register_type::<CameraSensor>();
        app.register_type_data::<CameraSensor, InspectorEguiImpl>();
        app.add_plugins(bevy_inspector_egui::quick::WorldInspectorPlugin::new());
        app.init_resource::<CameraInspectorState>();
    }
    #[cfg(not(feature = "window"))]
    {
        app.add_systems(Startup, setup);
    }

    app.add_systems(PostUpdate, update);
    app.add_systems(Update, debug_print_sensor_pixels);

    app.insert_resource(ClearColor(Color::srgb_u8(0, 0, 0)));

    let (s, r) = crossbeam::channel::unbounded();

    let render_app = app
        .insert_resource(MainWorldReceiver(r))
        .sub_app_mut(RenderApp);

    let mut graph = render_app.world_mut().resource_mut::<RenderGraph>();
    graph.add_node(ImageCopy, ImageCopyDriver);
    graph.add_node_edge(bevy::render::graph::CameraDriverLabel, ImageCopy);

    render_app
        .insert_resource(RenderWorldSender(s))
        // Make ImageCopiers accessible in RenderWorld system and plugin
        .add_systems(ExtractSchedule, image_copy_extract)
        // Receives image data from buffer to channel
        // so we need to run it after the render graph is done
        .add_systems(
            Render,
            receive_image_from_buffer.after(RenderSystems::Render),
        );

    app.run();
}

fn debug_print_sensor_pixels(query: Query<&CameraSensor>, images: Res<Assets<Image>>) {
    for (index, sensor) in query.iter().enumerate() {
        let data = images
            .get(sensor.cpu_image.id())
            .unwrap()
            .data
            .as_ref()
            .unwrap();

        if data.len() < 4 {
            println!("Sensor {} → (no pixel data yet)", index);
            continue;
        }
        let r = data[0];
        let g = data[1];
        let b = data[2];
        let a = data[3];

        if UVec3::new(r.into(), g.into(), b.into()) != UVec3::ZERO {
            println!(
                "Sensor {}, resolution: {} → Top-left pixel RGBA = ({}, {}, {}, {})",
                index, sensor.resolution, r, g, b, a
            );
        }
    }
}

/// runs in render world after Render stage to send image from buffer via channel (receiver is in main world)
fn receive_image_from_buffer(
    image_copiers: Res<ImageCopiers>,
    render_device: Res<RenderDevice>,
    sender: Res<RenderWorldSender>,
) {
    for (entity, image_copier) in image_copiers.0.iter() {
        if !image_copier.enabled() {
            continue;
        }

        // Finally time to get our data back from the gpu.
        // First we get a buffer slice which represents a chunk of the buffer (which we
        // can't access yet).
        // We want the whole thing so use unbounded range.
        let buffer_slice = image_copier.buffer.slice(..);

        // Now things get complicated. WebGPU, for safety reasons, only allows either the GPU
        // or CPU to access a buffer's contents at a time. We need to "map" the buffer which means
        // flipping ownership of the buffer over to the CPU and making access legal. We do this
        // with `BufferSlice::map_async`.
        //
        // The problem is that map_async is not an async function so we can't await it. What
        // we need to do instead is pass in a closure that will be executed when the slice is
        // either mapped or the mapping has failed.
        //
        // The problem with this is that we don't have a reliable way to wait in the main
        // code for the buffer to be mapped and even worse, calling get_mapped_range or
        // get_mapped_range_mut prematurely will cause a panic, not return an error.
        //
        // Using channels solves this as awaiting the receiving of a message from
        // the passed closure will force the outside code to wait. It also doesn't hurt
        // if the closure finishes before the outside code catches up as the message is
        // buffered and receiving will just pick that up.
        //
        // It may also be worth noting that although on native, the usage of asynchronous
        // channels is wholly unnecessary, for the sake of portability to Wasm
        // we'll use async channels that work on both native and Wasm.

        let (s, r) = crossbeam::channel::bounded(1);

        // Maps the buffer so it can be read on the cpu
        buffer_slice.map_async(MapMode::Read, move |r| match r {
            // This will execute once the gpu is ready, so after the call to poll()
            Ok(r) => s.send(r).expect("Failed to send map update"),
            Err(err) => panic!("Failed to map buffer {err}"),
        });

        // In order for the mapping to be completed, one of three things must happen.
        // One of those can be calling `Device::poll`. This isn't necessary on the web as devices
        // are polled automatically but natively, we need to make sure this happens manually.
        // `Maintain::Wait` will cause the thread to wait on native but not on WebGpu.

        // This blocks until the gpu is done executing everything
        render_device
            .poll(PollType::Wait)
            .expect("Failed to poll device for map async");

        // This blocks until the buffer is mapped
        r.recv().expect("Failed to receive the map_async message");

        // This could fail on app exit, if Main world clears resources (including receiver) while Render world still renders
        let _ = sender.send((*entity, buffer_slice.get_mapped_range().to_vec()));

        // We need to make sure all `BufferView`'s are dropped before we do what we're about
        // to do.
        // Unmap so that we can copy to the staging buffer in the next iteration.
        image_copier.buffer.unmap();
    }
}

fn update(
    mut camera_sensors: Query<(Entity, &mut CameraSensor)>,
    receiver: Res<MainWorldReceiver>,
    mut images: ResMut<Assets<Image>>,
    // mut app_exit_writer: MessageWriter<AppExit>,
    // mut file_number: Local<u32>,
) {
    // We don't want to block the main world on this,
    // so we use try_recv which attempts to receive without blocking
    while let Ok((entity, data)) = receiver.try_recv() {
        for (camera, sensor) in camera_sensors.iter_mut() {
            // Copy receiver image to camera cpu image.
            if camera == entity {
                let img_bytes = images.get_mut(sensor.cpu_image.id()).unwrap();
                // We need to ensure that this works regardless of the image dimensions
                // If the image became wider when copying from the texture to the buffer,
                // then the data is reduced to its original size when copying from the buffer to the image.
                let row_bytes = img_bytes.width() as usize
                    * img_bytes.texture_descriptor.format.pixel_size().unwrap();
                let aligned_row_bytes = RenderDevice::align_copy_bytes_per_row(row_bytes);
                if row_bytes == aligned_row_bytes {
                    img_bytes.data.as_mut().unwrap().clone_from(&data);
                } else {
                    // shrink data to original image size
                    img_bytes.data = Some(
                        data.chunks(aligned_row_bytes)
                            .take(img_bytes.height() as usize)
                            .flat_map(|row| &row[..row_bytes.min(row.len())])
                            .cloned()
                            .collect(),
                    );
                }

                // Save to file or do whatever here.

                //         // Create RGBA Image Buffer
                //         let img = match img_bytes.clone().try_into_dynamic() {
                //             Ok(img) => img.to_rgba8(),
                //             Err(e) => panic!("Failed to create image buffer {e:?}"),
                //         };

                //         // Prepare directory for images, test_images in bevy folder is used here for example
                //         // You should choose the path depending on your needs
                //         let images_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test_images");
                //         info!("Saving image to: {images_dir:?}");
                //         std::fs::create_dir_all(&images_dir).unwrap();

                //         // Choose filename starting from 000.png
                //         let image_path = images_dir.join(format!("{:03}.png", file_number.deref()));
                //         *file_number.deref_mut() += 1;

                //         // Finally saving image to file, this heavy blocking operation is kept here
                //         // for example simplicity, but in real app you should move it to a separate task
                //         if let Err(e) = img.save(image_path) {
                //             panic!("Failed to save image: {e}");
                //         };
            }
        }
    }
}

impl ImageCopier {
    pub fn new(
        src_image: Handle<Image>,
        size: Extent3d,
        render_device: &RenderDevice,
    ) -> ImageCopier {
        let padded_bytes_per_row =
            RenderDevice::align_copy_bytes_per_row((size.width) as usize) * 4;

        let cpu_buffer = render_device.create_buffer(&BufferDescriptor {
            label: None,
            size: padded_bytes_per_row as u64 * size.height as u64,
            usage: BufferUsages::MAP_READ | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        ImageCopier {
            buffer: cpu_buffer,
            src_image,
            enabled: Arc::new(AtomicBool::new(true)),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }
}

/// Extracting `ImageCopier`s into render world, because `ImageCopyDriver` accesses them
fn image_copy_extract(
    mut commands: Commands,
    image_copiers: Extract<Query<(Entity, &ImageCopier)>>,
) {
    let extracted: Vec<(Entity, ImageCopier)> = image_copiers
        .iter()
        .map(|(entity, copier)| (entity, copier.clone()))
        .collect();

    commands.insert_resource(ImageCopiers(extracted));
}

/// `RenderGraph` label for `ImageCopyDriver`
#[derive(Debug, PartialEq, Eq, Clone, Hash, RenderLabel)]
struct ImageCopy;

/// `RenderGraph` node
#[derive(Default)]
struct ImageCopyDriver;

// Copies image content from render target to buffer
impl render_graph::Node for ImageCopyDriver {
    fn run(
        &self,
        _graph: &mut RenderGraphContext,
        render_context: &mut RenderContext,
        world: &World,
    ) -> Result<(), NodeRunError> {
        let image_copiers = world.get_resource::<ImageCopiers>().unwrap();
        let gpu_images = world
            .get_resource::<RenderAssets<bevy::render::texture::GpuImage>>()
            .unwrap();

        for (_entity, image_copier) in image_copiers.iter() {
            if !image_copier.enabled() {
                continue;
            }

            let src_image = gpu_images.get(&image_copier.src_image).unwrap();

            let mut encoder = render_context
                .render_device()
                .create_command_encoder(&CommandEncoderDescriptor::default());

            let block_dimensions = src_image.texture_format.block_dimensions();
            let block_size = src_image.texture_format.block_copy_size(None).unwrap();

            // Calculating correct size of image row because
            // copy_texture_to_buffer can copy image only by rows aligned wgpu::COPY_BYTES_PER_ROW_ALIGNMENT
            // That's why image in buffer can be little bit wider
            // This should be taken into account at copy from buffer stage
            let padded_bytes_per_row = RenderDevice::align_copy_bytes_per_row(
                (src_image.size.width as usize / block_dimensions.0 as usize) * block_size as usize,
            );

            encoder.copy_texture_to_buffer(
                src_image.texture.as_image_copy(),
                TexelCopyBufferInfo {
                    buffer: &image_copier.buffer,
                    layout: TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(
                            std::num::NonZero::<u32>::new(padded_bytes_per_row as u32)
                                .unwrap()
                                .into(),
                        ),
                        rows_per_image: None,
                    },
                },
                src_image.size,
            );

            let render_queue = world.get_resource::<RenderQueue>().unwrap();
            render_queue.submit(std::iter::once(encoder.finish()));
        }

        Ok(())
    }
}

#[cfg(feature = "window")]
fn preview_camera_image(
    ui: &mut egui::Ui,
    inspector: InspectorUi<'_, '_>,
    id: egui::Id,
    resolution: UVec2,
    render_target_image: &Handle<Image>,
) -> bool {
    let g = num::integer::gcd(resolution.x, resolution.y);
    ui.label(format!(
        "Aspect Ratio: {}/{}",
        resolution.x / g,
        resolution.y / g
    ));

    // === Resolve Texture ==========================================================
    let tex_id_opt = inspector
        .context
        .world
        .as_mut()
        .unwrap()
        .get_resource_mut::<EguiUserTextures>()
        .unwrap()
        .image_id(render_target_image);

    if tex_id_opt.is_none() {
        ui.colored_label(egui::Color32::RED, "Preview unavailable");
        return false;
    }

    let tex_id = tex_id_opt.unwrap();

    let mut preview_state = inspector
        .context
        .world
        .as_mut()
        .unwrap()
        .get_resource_mut::<CameraInspectorState>()
        .unwrap();

    let aspect = resolution.y as f32 / resolution.x as f32;
    let width = 200.0;
    let max_height = 150.0;
    let mut height = width * aspect;
    height = height.min(max_height);

    ui.group(|ui| {
        ui.horizontal(|ui| {
            ui.label(format!("Camera Preview"));

            let is_full = preview_state.fullscreen == Some(id);

            if !is_full {
                if ui.button("Fullscreen").clicked() {
                    preview_state.fullscreen = Some(id);
                }
            } else {
                if ui.button("Exit Fullscreen").clicked() {
                    preview_state.fullscreen = None;
                }
            }
        });

        ui.image(egui::load::SizedTexture::new(
            tex_id,
            egui::vec2(width, height),
        ));
    });

    if preview_state.fullscreen == Some(id) {
        let aspect = resolution.y as f32 / resolution.x as f32;

        egui::Window::new(format!("Sensor Sensor Fullscreen"))
            .collapsible(false)
            .title_bar(false)
            .show(ui.ctx(), |ui| {
                let app_rect = ui.max_rect();

                let title_bar_height = 32.0;
                let title_bar_rect = {
                    let mut rect = app_rect;
                    rect.max.y = rect.min.y + title_bar_height;
                    rect
                };

                custom_title_bar(
                    ui,
                    title_bar_rect,
                    &format!("Camera Sensor Fullscreen"),
                    || {
                        preview_state.fullscreen = None;
                    },
                );

                let avail = ui.available_size();
                let width = avail.x;
                let height = width * aspect;

                ui.image(egui::load::SizedTexture::new(
                    tex_id,
                    egui::vec2(width, height),
                ));
            });
    }

    false
}

#[cfg(feature = "window")]
impl InspectorPrimitive for CameraSensor {
    fn ui(
        &mut self,
        ui: &mut egui::Ui,
        _options: &dyn std::any::Any,
        id: egui::Id,
        inspector: InspectorUi<'_, '_>,
    ) -> bool {
        ui.horizontal(|ui| {
            ui.label("Resolution:");

            let mut x = self.resolution.x;
            let mut y = self.resolution.y;

            if ui
                .add(egui::DragValue::new(&mut x).range(1..=4096))
                .changed()
                | ui.add(egui::DragValue::new(&mut y).range(1..=4096))
                    .changed()
            {
                self.resolution.x = x;
                self.resolution.y = y;
            }
        });

        preview_camera_image(
            ui,
            inspector,
            id,
            self.resolution,
            &self.render_target_image,
        )
    }

    fn ui_readonly(
        &self,
        ui: &mut egui::Ui,
        _opts: &dyn std::any::Any,
        id: egui::Id,
        inspector: InspectorUi<'_, '_>,
    ) {
        ui.label(format!(
            "Resolution: {}x{}",
            self.resolution.x, self.resolution.y
        ));

        preview_camera_image(
            ui,
            inspector,
            id,
            self.resolution,
            &self.render_target_image,
        );
    }
}

fn spawn_cube_with_sensor(
    commands: &mut Commands,
    meshes: &mut Assets<Mesh>,
    images: &mut Assets<Image>,
    position: Vec3,
    resolution: UVec2,
    render_device: &RenderDevice,
    color: Color,
    name: &str,
    materials: &mut Assets<StandardMaterial>,
    #[cfg(feature = "window")] egui_textures: &mut EguiUserTextures,
) -> Entity {
    let size = Extent3d {
        width: resolution.x,
        height: resolution.y,
        ..Default::default()
    };

    // This is the texture that will be rendered to.
    let mut render_target_image =
        Image::new_target_texture(size.width, size.height, TextureFormat::bevy_default());
    render_target_image.texture_descriptor.usage |= TextureUsages::COPY_SRC;
    let render_target_image_handle = images.add(render_target_image);

    // This is the texture that will be copied to.
    let cpu_image =
        Image::new_target_texture(size.width, size.height, TextureFormat::bevy_default());
    let cpu_image_handle = images.add(cpu_image);

    // Egui texture registration
    #[cfg(feature = "window")]
    egui_textures.add_image(EguiTextureHandle::Strong(
        render_target_image_handle.clone(),
    ));

    let cube = commands
        .spawn((
            Name::new(name.to_string()),
            MovableCube,
            Mesh3d(meshes.add(Cuboid::new(1.0, 5.0, 1.0))),
            MeshMaterial3d(materials.add(color)),
            Transform::from_translation(position),
        ))
        .id();

    commands.entity(cube).with_children(|parent| {
        parent.spawn((
            ImageCopier::new(render_target_image_handle.clone(), size, render_device),
            Camera3d::default(),
            Camera {
                target: RenderTarget::Image(render_target_image_handle.clone().into()),
                ..Default::default()
            },
            CameraSensor {
                resolution,
                render_target_image: render_target_image_handle.clone(),
                cpu_image: cpu_image_handle,
            },
            // Offset camera behind the cube
            Transform::from_xyz(0.0, 1.5, 3.0).looking_at(Vec3::ZERO, Vec3::Y),
        ));
    });

    cube
}

fn setup(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut images: ResMut<Assets<Image>>,
    render_device: Res<RenderDevice>,
    #[cfg(feature = "window")] mut egui_user_textures: ResMut<EguiUserTextures>,
    #[cfg(feature = "window")] mut egui_global_settings: ResMut<EguiGlobalSettings>,
) {
    #[cfg(feature = "window")]
    {
        egui_global_settings.auto_create_primary_context = false;
    }

    commands.spawn((
        Name::new("Center Circle".to_string()),
        Mesh3d(meshes.add(Circle::new(4.0))),
        MeshMaterial3d(materials.add(Color::WHITE)),
        Transform::from_rotation(Quat::from_rotation_x(-std::f32::consts::FRAC_PI_2)),
    ));

    let cube1 = spawn_cube_with_sensor(
        &mut commands,
        &mut meshes,
        &mut images,
        Vec3::new(0.0, 2.5, 0.0),
        UVec2::new(1024, 576),
        &render_device,
        Color::srgb_u8(0, 0, 255),
        "Blue Cuboid",
        &mut materials,
        #[cfg(feature = "window")]
        &mut egui_user_textures,
    );

    commands.entity(cube1).insert(CubeControl::Wasd);

    let cube2 = spawn_cube_with_sensor(
        &mut commands,
        &mut meshes,
        &mut images,
        Vec3::new(3.0, 2.5, -2.0),
        UVec2::new(800, 450),
        &render_device,
        Color::srgb_u8(255, 0, 0),
        "Red Cuboid",
        &mut materials,
        #[cfg(feature = "window")]
        &mut egui_user_textures,
    );
    commands.entity(cube2).insert(CubeControl::Arrows);

    let cube3 = spawn_cube_with_sensor(
        &mut commands,
        &mut meshes,
        &mut images,
        Vec3::new(-3.0, 2.5, -2.0),
        UVec2::new(800, 450),
        &render_device,
        Color::srgb_u8(0, 255, 0),
        "Green Cuboid",
        &mut materials,
        #[cfg(feature = "window")]
        &mut egui_user_textures,
    );
    commands.entity(cube3).insert(CubeControl::Arrows);

    commands.spawn((
        PointLight {
            shadows_enabled: true,
            ..Default::default()
        },
        Transform::from_xyz(4.0, 8.0, 4.0),
    ));

    #[cfg(feature = "window")]
    commands.spawn((
        Name::new("Primary Camera".to_string()),
        Camera3d::default(),
        PanOrbitCamera::default(),
        PrimaryEguiContext,
        Transform::from_xyz(-5.0, 5.0, 10.0).looking_at(Vec3::ZERO, Vec3::Y),
    ));
}

#[cfg(feature = "window")]
fn custom_title_bar(ui: &mut egui::Ui, rect: egui::Rect, title: &str, mut close_fn: impl FnMut()) {
    use egui::{Align2, FontId, UiBuilder};

    let painter = ui.painter();

    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        title,
        FontId::proportional(20.0),
        ui.style().visuals.text_color(),
    );

    ui.scope_builder(
        UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
        |ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.visuals_mut().button_frame = false;

            ui.add_space(6.0);

            if ui
                .button(egui::RichText::new("❌").size(20.0))
                .on_hover_text("Exit fullscreen")
                .clicked()
            {
                close_fn();
            }
        },
    );
}

#[cfg(feature = "window")]
fn move_cube_system(
    time: Res<Time>,
    keyboard: Res<ButtonInput<KeyCode>>,
    mut query: Query<(&CubeControl, &mut Transform), With<MovableCube>>,
) {
    let dt = time.delta_secs();
    let speed = 4.0;

    for (control, mut transform) in &mut query {
        let mut input = Vec3::ZERO;

        match control {
            CubeControl::Wasd => {
                if keyboard.pressed(KeyCode::KeyW) {
                    input.z -= 1.0;
                }
                if keyboard.pressed(KeyCode::KeyS) {
                    input.z += 1.0;
                }
                if keyboard.pressed(KeyCode::KeyA) {
                    input.x -= 1.0;
                }
                if keyboard.pressed(KeyCode::KeyD) {
                    input.x += 1.0;
                }
            }

            CubeControl::Arrows => {
                if keyboard.pressed(KeyCode::ArrowUp) {
                    input.z -= 1.0;
                }
                if keyboard.pressed(KeyCode::ArrowDown) {
                    input.z += 1.0;
                }
                if keyboard.pressed(KeyCode::ArrowLeft) {
                    input.x -= 1.0;
                }
                if keyboard.pressed(KeyCode::ArrowRight) {
                    input.x += 1.0;
                }
            }
        }

        if input != Vec3::ZERO {
            transform.translation += input.normalize() * speed * dt;
        }
    }
}
