"""One-shot raster decoder embedded in shell-tool. No shell or MCP server."""
import argparse
import io
import os
import resource
import shlex
import stat
import sys
import warnings

LIMIT = 1024 * 1024
resource.setrlimit(resource.RLIMIT_FSIZE, (LIMIT, LIMIT))
resource.setrlimit(resource.RLIMIT_AS, (768 * LIMIT, 768 * LIMIT))
try:
    from PIL import Image, ImageOps
except ImportError:
    sys.exit(6)


def arguments():
    parser = argparse.ArgumentParser(add_help=False, allow_abbrev=False)
    parser.add_argument('--crop', type=int, nargs=4)
    parser.add_argument('--max-edge', type=int, default=1600)
    parser.add_argument('path')
    try:
        args = parser.parse_args(shlex.split(sys.argv[1]))
    except ValueError:
        sys.exit(2)
    if not 128 <= args.max_edge <= 2048:
        sys.exit(2)
    return args


def read_image(path):
    parts = path.split('/')
    if path.startswith('/') or '..' in parts or not parts[-1]:
        sys.exit(3)
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    parent = os.open('.', flags | os.O_DIRECTORY)
    try:
        for part in parts[:-1]:
            if part and part != '.':
                child = os.open(part, flags | os.O_DIRECTORY, dir_fd=parent)
                os.close(parent)
                parent = child
        with open(parts[-1], 'rb', opener=lambda name, _: os.open(name, flags, dir_fd=parent)) as src:
            info = os.fstat(src.fileno())
            if not stat.S_ISREG(info.st_mode):
                sys.exit(3)
            if not 0 < info.st_size <= 24 * LIMIT:
                sys.exit(4)
            return src.read(info.st_size)
    except OSError:
        sys.exit(3)
    finally:
        os.close(parent)


def render(data, args):
    # Decode the first frame only. Crop *before* resizing; never forward file
    # metadata, trailing bytes, or the original compressed stream to the model.
    with Image.open(io.BytesIO(data), formats=('PNG', 'JPEG', 'GIF', 'WEBP')) as src:
        if src.width * src.height > 32_000_000:
            sys.exit(4)
        image = ImageOps.exif_transpose(src)
    label = f'{image.width}x{image.height} px'
    if args.crop:
        x, y, w, h = args.crop
        if min(x, y) < 0 or min(w, h) < 1 or x + w > image.width or y + h > image.height:
            sys.exit(5)
        image = image.crop((x, y, x + w, y + h))
        label += f', crop {w}x{h} at {x},{y}'
    alpha = 'A' in image.getbands() or 'transparency' in image.info
    image = image.convert('RGBA' if alpha else 'RGB')
    image.info.clear()
    image.thumbnail((args.max_edge, args.max_edge), Image.Resampling.LANCZOS)
    buf = io.BytesIO()
    image.save(buf, 'PNG')
    if buf.tell() > LIMIT:
        if alpha:
            background = Image.new('RGB', image.size, 'white')
            background.paste(image, mask=image.getchannel('A'))
            image = background
        for size in (args.max_edge, 1280, 896, 640):
            image.thumbnail((size, size), Image.Resampling.LANCZOS)
            buf = io.BytesIO()
            image.save(buf, 'JPEG', quality=90)
            if buf.tell() <= LIMIT:
                break
        else:
            sys.exit(4)
    print(f'{label} -> {image.width}x{image.height} preview', file=sys.stderr)
    sys.stdout.buffer.write(buf.getbuffer())


warnings.simplefilter('ignore')
options = arguments()
try:
    render(read_image(options.path), options)
except Exception:
    sys.exit(4)
