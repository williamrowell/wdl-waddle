version 1.1

import "lib.wdl" as lib

# Conditions, scatters, sub-workflows and resource-only values, for
# scripts/crosscheck.py.
workflow main {
  input {
    Array[File] files
    File other
  }

  # read before it is written
  Int big = size_of.lines * 2

  call lib.count as size_of { input: file = other }
  call lib.count as gate { input: file = other }

  scatter (file in files) {
    # `big` only sets the memory
    call lib.copy as each { input: file = file, mem_gb = big }
  }
  if (gate.lines > 1) {
    call lib.copy as sometimes { input: file = other }
    call lib.pair as inside { input: one = other, two = other }
  }
  call lib.pair as outside { input: one = each.out[0], two = other, mem_gb = big }
  scatter (i in range(gate.lines)) {
    call lib.count as repeated { input: file = other }
  }

  output {
    Array[File] copies = each.out
    File? gated = sometimes.log
    File? gated_pair = inside.b
    String? gated_label = inside.label
    File from_first = outside.a
    File unrelated = outside.b
    Array[Int] counts = repeated.lines
  }
}
