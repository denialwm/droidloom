# The DMA-BUF system heap, which NVIDIA GPUs need and NixOS's kernel leaves out,
# built from that kernel's own source.
{ stdenv, kernel }:
stdenv.mkDerivation {
  pname = "droidloom-dma-heap";
  inherit (kernel) version src;
  nativeBuildInputs = kernel.moduleBuildDependencies;
  hardeningDisable = [ "pic" ];
  unpackPhase = ''
    if [ -d $src ]; then
      cp $src/drivers/dma-buf/dma-heap.c $src/drivers/dma-buf/heaps/system_heap.c .
    else
      tar -xf $src --wildcards --transform 's|.*/||' \
        '*/drivers/dma-buf/dma-heap.c' '*/drivers/dma-buf/heaps/system_heap.c'
    fi
    mv dma-heap.c core.c
    cp ${./dma-heap.c} droidloom_dma_heap.c
    echo 'obj-m := droidloom_dma_heap.o' > Makefile
  '';
  buildPhase = ''
    make -C ${kernel.dev}/lib/modules/${kernel.modDirVersion}/build M=$PWD modules
  '';
  installPhase = ''
    install -D droidloom_dma_heap.ko $out/droidloom_dma_heap.ko
  '';
}
