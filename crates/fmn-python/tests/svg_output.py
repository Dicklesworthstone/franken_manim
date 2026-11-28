"""Actual native SVG output: geometry, lifecycle, view, and publication failure."""
from pathlib import Path
import base64
import hashlib
import tempfile
import xml.etree.ElementTree as ET

import numpy as np
import manimlib as m
from fmn_python import render_scenes

NS = {'s': 'http://www.w3.org/2000/svg'}


def paths(path):
    root = ET.fromstring(path.read_bytes())
    assert root.tag == '{http://www.w3.org/2000/svg}svg'
    assert not root.findall('.//s:image', NS), 'vector export embedded raster pixels'
    assert not root.findall('.//s:text', NS), 'text must retain native outlines, not host fonts'
    return root, root.findall('s:path', NS)


class Diagram(m.Scene):
    def construct(self):
        self.box = m.Square(fill_color=m.RED, fill_opacity=1)
        self.add(self.box)
        self.play(self.box.animate.shift(2 * m.RIGHT), run_time=0.5)
        self.add(m.Text('Native').shift(m.UP), m.Tex(r'x^2 + y^2').shift(m.DOWN))


with tempfile.TemporaryDirectory(prefix='fmn-native-svg-') as directory:
    root = Path(directory)
    first = root / 'diagram.svg'
    scene = Diagram()
    result = scene.render(first, resolution=(160, 90), fps=8, threads=1)
    assert result.format == 'svg' and result.frame_count == 1
    assert result.engine == 'native-svg' and not result.certified
    assert result.digest == hashlib.sha256(first.read_bytes()).hexdigest()
    assert result.bytes == first.stat().st_size
    assert abs(scene.box.get_center()[0] - 2) < 1e-5, 'skip mode lost animation endpoint'
    document, shapes = paths(first)
    assert float(document.attrib['width']) == 160
    assert float(document.attrib['height']) == 90
    assert len(shapes) > 5, 'native text or math glyphs missing'
    for threads in (4, 16):
        replay = root / f'replay-{threads}.svg'
        Diagram().render(replay, resolution=(160, 90), fps=8, threads=threads)
        assert first.read_bytes() == replay.read_bytes(), 'thread budget changed vector bytes'
    before = first.read_bytes()
    try:
        Diagram().render(first, resolution=(160, 90), fps=8, threads=1)
    except Exception:
        pass
    else:
        raise AssertionError('SVG overwrite succeeded')
    assert first.read_bytes() == before

    class Transparent(m.Scene):
        def construct(self):
            self.camera.background_rgba[3] = 0
            self.box = m.Square(fill_opacity=1)
            self.box.set_stroke(behind=True, width=4)
            self.add(self.box)
    transparent = root / 'transparent.svg'
    Transparent().render(transparent, resolution=(160, 90), fps=8)
    _, elements = paths(transparent)
    assert len(elements) == 2, 'expected only stroke-behind then fill, no background'
    assert elements[0].attrib['fill'] == 'none'
    assert elements[1].attrib['stroke'] == 'none'

    class Scatter(m.Scene):
        def construct(self):
            self.camera.background_rgba[3] = 0
            self.dots = m.DotCloud([[-1, 0, 0], [1, 0, 0], [3, 0, 0], [4, 0, 0]])
            self.dots.set_radii([0.125, 0.25, 0, 0.5])
            self.dots.data['rgba'][:] = [[1, 0, 0, 0.25], [0, 0, 1, 0.75],
                                        [1, 1, 1, 1], [1, 1, 1, 0]]
            self.dots.stretch(2, 0, about_point=m.ORIGIN)
            self.add(self.dots, m.TrueDot([0, -1.5, 0], radius=0.15,
                                         color=m.GREEN, opacity=0.6), m.Square(side_length=0.25))
            self.wait(0.125)
            self.dots.shift(0.25 * m.RIGHT)

    scatter_bytes = None
    for threads in (1, 4, 16):
        scatter = root / f'scatter-{threads}.svg'
        scene = Scatter()
        receipt = scene.render(scatter, resolution=(160, 90), fps=8, threads=threads)
        assert receipt.engine == 'native-svg'
        _, elements = paths(scatter)
        assert len(elements) == 4, 'two painted records, TrueDot, then the vector overlay'
        assert elements[0].attrib['fill'].lower() == '#ff0000'
        assert elements[1].attrib['fill'].lower() == '#0000ff'
        assert float(elements[0].attrib['fill-opacity']) == 0.25
        assert float(elements[1].attrib['fill-opacity']) == 0.75
        assert elements[0].attrib['stroke'] == elements[1].attrib['stroke'] == 'none'
        assert abs(float(elements[2].attrib['fill-opacity']) - 0.6) < 1e-6
        assert elements[3].attrib['stroke'] != 'none'
        assert abs(scene.dots.get_points()[0, 0] + 1.75) < 1e-5
        if scatter_bytes is None:
            scatter_bytes = scatter.read_bytes()
        else:
            assert scatter.read_bytes() == scatter_bytes, 'scatter vector bytes depend on threads'

    pixels = np.array([
        [[255, 0, 0, 255], [0, 255, 0, 128]],
        [[0, 0, 255, 64], [255, 255, 0, 0]],
    ], dtype=np.uint8)

    class Illustrated(m.Scene):
        def construct(self):
            self.camera.background_rgba[3] = 0
            self.image = m.ImageMobject(pixels, height=3)
            self.image.data['opacity'][:] = 0.5
            underlay = m.Square(side_length=4, fill_color=m.BLUE,
                                fill_opacity=1, stroke_width=0)
            annotation = m.Square(side_length=0.5, fill_color=m.YELLOW,
                                  fill_opacity=1, stroke_width=0)
            self.add(underlay, self.image, annotation)
            self.wait(0.125)
            self.image.shift(m.RIGHT)

    illustrated_bytes = None
    for threads in (1, 4, 16):
        illustrated = root / f'illustrated-{threads}.svg'
        scene = Illustrated()
        receipt = scene.render(illustrated, resolution=(160, 90), fps=8, threads=threads)
        assert receipt.engine == 'native-svg' and receipt.frame_count == 1
        assert receipt.digest == hashlib.sha256(illustrated.read_bytes()).hexdigest()
        assert len(receipt.image_inputs) == 1
        assert receipt.image_inputs[0]['decoder'] == 'embedded-rgba8'
        assert receipt.image_inputs[0]['rgba_sha256'] == hashlib.sha256(pixels.tobytes()).hexdigest()
        document = ET.fromstring(illustrated.read_bytes())
        children = list(document)
        assert [child.tag.rsplit('}', 1)[-1] for child in children] == ['path', 'g', 'path']
        images = document.findall('.//s:image', NS)
        assert len(images) == 1
        assert float(children[1].attrib['opacity']) == 0.5
        uri = images[0].attrib['href']
        assert uri.startswith('data:image/png;base64,')
        embedded = base64.b64decode(uri.removeprefix('data:image/png;base64,'), validate=True)
        assert embedded[:8] == b'\x89PNG\r\n\x1a\n'
        asset = root / f'embedded-{threads}.png'
        asset.write_bytes(embedded)
        decoded = m.ImageMobject(asset).get_pixel_array()
        np.testing.assert_array_equal(decoded, np.pad(pixels, ((1, 1), (1, 1), (0, 0)),
                                                     mode='wrap'))
        np.testing.assert_array_equal(scene.image.get_pixel_array(), pixels)
        assert abs(scene.image.get_center()[0] - 1) < 1e-5
        if illustrated_bytes is None:
            illustrated_bytes = illustrated.read_bytes()
        else:
            assert illustrated.read_bytes() == illustrated_bytes

    class VaryingImageOpacity(m.Scene):
        def construct(self):
            image = m.ImageMobject(pixels)
            image.data['opacity'][0] = 0.25
            self.add(image)

    image_refused = root / 'image-opacity-refused.svg'
    try:
        VaryingImageOpacity().render(image_refused, resolution=(160, 90), fps=8)
    except m._CapabilityError as error:
        assert 'per-vertex image opacity' in str(error)
    else:
        raise AssertionError('SVG silently flattened image opacity variation')
    assert not image_refused.exists()

    class Glow(m.Scene):
        def construct(self):
            self.add(m.GlowDot())
    glow = root / 'glow.svg'
    try:
        Glow().render(glow, resolution=(160, 90), fps=8)
    except Exception as error:
        assert 'SVG export' in str(error) and 'dot glow' in str(error)
    else:
        raise AssertionError('SVG discarded the native radial glow profile')
    assert not glow.exists()

    class Failed(m.Scene):
        def construct(self):
            self.add(m.Circle())
            self.wait(0.25)
            raise RuntimeError('deliberate vector scene failure')
    failed = root / 'failed.svg'
    try:
        Failed().render(failed, resolution=(160, 90), fps=8)
    except RuntimeError as error:
        assert 'deliberate vector' in str(error)
    else:
        raise AssertionError('failed scene published')
    assert not failed.exists()

    class Depth(m.Scene):
        def construct(self):
            self.add(m.Square().apply_depth_test())
    rejected = root / 'depth.svg'
    try:
        Depth().render(rejected, resolution=(160, 90), fps=8)
    except Exception as error:
        assert 'SVG export' in str(error) and 'depth' in str(error)
    else:
        raise AssertionError('depth semantics were discarded')
    assert not rejected.exists()

    imperative = m.Scene()
    with imperative.render_session(root / 'imperative.svg', resolution=(160, 90), fps=8) as session:
        box = m.Square()
        imperative.add(box)
        imperative.play(box.animate.shift(m.LEFT), run_time=0.25)
    assert session.result.frame_count == 1
    assert abs(box.get_center()[0] + 1) < 1e-5
    assert paths(root / 'imperative.svg')[1]

    batch = render_scenes({'first': Diagram, 'second': Transparent}, root / 'batch',
                         format='svg', resolution=(160, 90), fps=8, threads=1)
    assert batch.ok, batch.as_dict()
    assert (root / 'batch' / 'first.svg').exists()
    assert (root / 'batch' / 'second.svg').exists()
    _svg_document = first.read_bytes()
    _svg_thread_counts = 3
    _svg_failure_paths = 4
    _svg_image_document = illustrated_bytes
    _svg_image_thread_counts = 3
    _svg_image_failure_paths = 1

print('native SVG output acceptance passed')
