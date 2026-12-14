version 1.1

task count {
  input {
    File file
    Int mem_gb = 1
  }
  command <<< wc -l < ~{file} >>>
  output { Int lines = read_int(stdout()) }
  runtime {
    docker: "ubuntu"
    memory: mem_gb + " GB"
  }
}

task copy {
  input {
    File file
    Int cores = 1
    Int mem_gb = cores * 2
  }
  command <<< cp --threads ~{cores} ~{file} out >>>
  output {
    File out = "out"
    File log = "log"
  }
  runtime {
    docker: "ubuntu"
    cpu: cores
    memory: mem_gb + " GB"
  }
}

workflow pair {
  input {
    File one
    File two
    Int mem_gb = 4
  }
  call copy as first { input: file = one, mem_gb = mem_gb }
  call copy as second { input: file = two }
  output {
    File a = first.out
    File b = second.out
    String label = "pair"
  }
}
