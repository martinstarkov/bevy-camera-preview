# Bevy Camera Sensor to UI Preview & Headless Rendering Example

![Demo of camera preview in inspector UI.](demo.png)

This repository show how to:

- Capture rendered camera frames in Bevy (GPU to CPU to image)
- Display a live preview of a camera’s render target inside the [bevy_inspector_egui](https://github.com/jakobhellermann/bevy-inspector-egui) inspector panel
- Use a custom render graph node to copy textures into CPU-readable buffers
- Build a fully headless renderer (no window) using the Bevy render pipeline
- Attach camera sensors to entities and preview their output

---

## Running the Example

Just run:

```bash
cargo run
```

This launches the regular Bevy app (with a window) so you can move the camera, inspect entities, and preview camera sensor output. To run in headless, simply make sure the `window` feature is not enabled by default. This can be done by adding `--no-default-features`.

---

## Viewing Camera Previews in Inspector

Each colored cuboid (Blue, Red, Green) has its own `CameraSensor` mounted as a child entity.

To see the camera preview:

1. Open the bevy egui inspector.
2. In the entities tab, find one of the entities named:

   * **Red Cuboid**
   * **Green Cuboid**
   * **Blue Cuboid**
4. Under the entity children tab, select the `Camera3d` entity.
6. Scroll to find the `CameraSensor` component.
7. You will see:

   * A live preview of what the sensor camera is rendering
   * Buttons for fullscreen preview
   * Resolution settings and aspect ratio info

This functions like a mini viewport embedded inside the inspector UI.

---

### Bevy Inspector Egui - Custom Component UI

The `CameraSensor` component implements `InspectorPrimitive` to render:

* Resolution controls
* Aspect ratio
* Thumbnail preview
* Fullscreen preview window

### Headless Rendering (no window)

The pipeline is compatible with Bevy’s `headless_renderer` pattern.
This crate includes a full GPU to CPU readback implementation identical to the example from Bevy’s repo.

---

## Controls

| Action                            | Description                         |
| --------------------------------- | ----------------------------------- |
| **WASD**                          | Move Blue Cuboid                    |
| **Arrow Keys**                    | Move Red/Green Cuboids              |
| **Mouse + Drag (Primary Camera)** | Orbit view                          |
| **Mousewheel**                    | Zoom primary camera                 |
| **Inspector**                     | View preview and fullscreen cameras |

---

## License

MIT
