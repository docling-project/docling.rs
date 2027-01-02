# The Widget Guide

Short *intro* to **widgets**, with `code`, a formula $a^2 + b^2$, H2O and a [link](https://example.org/a_b). See also [Python](https://www.python.org/) and the [Install](#install) section.

- **Author:** A. Writer
- **Version:** 1.2

## Install

Run the command:

```
pip install widget
widget --init
```

Then, in this order:

1. Unpack the archive.

   It holds *two* files.

2. Build it:

   ```
   make
   make install
   ```

   The build

3. Check.

- a) letters
- b) as markers

- one
- two
    - nested
    - again

      deep paragraph
- three

### Options

- `-v, --verbose`
    - Say more.
- `--out FILE`
    - Where to write.

      Defaults to standard output.

### Terms

- **widget**
    - A thing.

      With two paragraphs.
- **gadget : noun**
    - Another.

## Tables

| Header 1   | Header 2                | Header 3                    |
|------------|-------------------------|-----------------------------|
| body row 1 | column 2                | column 3                    |
| body row 2 | Cells may span columns. | Cells may span columns.     |
| body row 3 | Cells may span rows.    | - Cells - contain - blocks. |
| body row 4 | Cells may span rows.    | - Cells - contain - blocks. |

| Inputs - A   | Inputs - B   | Output - A or B   |
|--------------|--------------|-------------------|
| False        | False        | False             |
| True         | False        | True              |

Prices in EUR

| Item       | Price                 |
|------------|-----------------------|
| Widget     | 10 [[1]](#footnote-1) |
| **Gadget** | 20                    |

Codes

|   Code | Meaning       |
|--------|---------------|
|      1 | one, or first |
|      2 | two           |

## Extras

**Note**

Mind the gap.

It is *wide*.

**Build status**

Green.

The plan of the building.

<!-- image -->

The legend stays.

$$E = mc^2$$

- `widget.make(name, size=1)`
    - Make a widget.
        - **param name:** its name
        - **param size:** how big

```python
>>> widget.make("x")
<Widget x>
```

Roses are red,  
violets are blue.

A quoted paragraph.

Jump to [Tables](#tables) or [the start](#top); `widget.make()` and `Widget`. An unresolved reference\_ and snake\_case\_name stay text. Citation [[CIT2002]](#footnote-cit2002).

[1] Taxes not included.

[CIT2002] A. Author. *A Book*. 2002.

The end.
