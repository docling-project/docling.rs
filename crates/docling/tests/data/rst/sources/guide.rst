:orphan:

.. _top:

================
The Widget Guide
================

Short *intro* to **widgets**, with ``code``, a formula :math:`a^2 + b^2`, H\ :sub:`2`\ O and
a `link <https://example.org/a_b>`_. See also Python_ and the `Install`_ section.

:Author: A. Writer
:Version: 1.2

.. contents:: Table of Contents

.. A comment nobody prints.

Install
-------

Run the command::

    pip install widget
    widget --init

Then, in this order:

1. Unpack the archive.

   It holds *two* files.

2. Build it:

   .. code-block:: bash
      :caption: The build

      make
      make install

3. Check.

a) letters
b) as markers

- one
- two

  + nested
  + again

    deep paragraph

- three

Options
~~~~~~~

-v, --verbose  Say more.
--out FILE     Where to write.

               Defaults to standard output.

Terms
~~~~~

widget
    A thing.

    With two paragraphs.

gadget : noun
    Another.

.. _tables:

Tables
------

+------------+------------+-----------+
| Header 1   | Header 2   | Header 3  |
+============+============+===========+
| body row 1 | column 2   | column 3  |
+------------+------------+-----------+
| body row 2 | Cells may span columns.|
+------------+------------+-----------+
| body row 3 | Cells may  | - Cells   |
+------------+ span rows. | - contain |
| body row 4 |            | - blocks. |
+------------+------------+-----------+

=====  =====  ======
   Inputs     Output
------------  ------
  A      B    A or B
=====  =====  ======
False  False  False
True   False  True
=====  =====  ======

.. list-table:: Prices in |cur|
   :header-rows: 1
   :widths: 10 20

   * - Item
     - Price
   * - Widget
     - 10 [#f1]_
   * - **Gadget**
     - 20

.. csv-table:: Codes
   :header: "Code", "Meaning"

   "1", "one, or first"
   "2", two

.. |cur| replace:: EUR

Extras
------

.. note:: Mind the gap.

   It is *wide*.

.. admonition:: Build status

   Green.

.. figure:: images/plan.png
   :alt: A plan

   The plan of the building.

   The legend stays.

.. math::

   E = mc^2

.. py:function:: widget.make(name, size=1)

   Make a widget.

   :param name: its name
   :param size: how big

>>> widget.make("x")
<Widget x>

| Roses are red,
| violets are blue.

    A quoted paragraph.

Jump to :ref:`tables` or :ref:`the start <top>`; :func:`widget.make` and :class:`~widget.Widget`.
An unresolved reference_ and snake_case_name stay text. Citation [CIT2002]_.

.. [#f1] Taxes not included.
.. [CIT2002] A. Author. *A Book*. 2002.

.. _Python: https://www.python.org/

----

The end.
