"""List the imports and exports of a wasm module (stdlib only)."""
import sys


def leb(data, pos):
    result = shift = 0
    while True:
        byte = data[pos]
        pos += 1
        result |= (byte & 0x7F) << shift
        shift += 7
        if not byte & 0x80:
            return result, pos


def name(data, pos):
    size, pos = leb(data, pos)
    return data[pos:pos + size].decode(), pos + size


def main(path):
    data = open(path, "rb").read()
    assert data[:4] == b"\0asm"
    pos = 8
    while pos < len(data):
        section_id = data[pos]
        size, pos = leb(data, pos + 1)
        end = pos + size
        if section_id == 2:  # import
            count, p = leb(data, pos)
            imports = []
            for _ in range(count):
                module, p = name(data, p)
                field, p = name(data, p)
                kind = data[p]
                p += 1
                if kind == 0:  # func
                    _, p = leb(data, p)
                    kind_name = "func"
                elif kind == 1:  # table
                    p += 1
                    flags, p = leb(data, p)
                    _, p = leb(data, p)
                    if flags & 1:
                        _, p = leb(data, p)
                    kind_name = "table"
                elif kind == 2:  # memory
                    flags, p = leb(data, p)
                    _, p = leb(data, p)
                    if flags & 1:
                        _, p = leb(data, p)
                    kind_name = "memory"
                else:  # global
                    p += 2
                    kind_name = "global"
                imports.append(f"{module}.{field} ({kind_name})")
            print(f"imports: {count}")
            for item in imports:
                print("  ", item)
        elif section_id == 7:  # export
            count, p = leb(data, pos)
            print(f"exports: {count}")
            for _ in range(count):
                field, p = name(data, p)
                kind = data[p]
                p += 1
                _, p = leb(data, p)
                print(f"   {field} (kind {kind})")
        pos = end


main(sys.argv[1])
