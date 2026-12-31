# Cross-compiler used by build.sh.
FROM rust:1-trixie
RUN apt-get update -qq \
    && apt-get install -y -qq --no-install-recommends cmake g++-mingw-w64-x86-64-posix nasm \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add x86_64-pc-windows-gnu \
    # A path that does not depend on the compiler version.
    && ln -s "$(dirname "$(x86_64-w64-mingw32-g++-posix -print-file-name=libstdc++.a)")" /mingw
ENV CC_x86_64_pc_windows_gnu=x86_64-w64-mingw32-gcc-posix \
    CXX_x86_64_pc_windows_gnu=x86_64-w64-mingw32-g++-posix \
    # Link the C++ runtime into the programs, so they run on a plain Windows installation.
    CXXSTDLIB_x86_64_pc_windows_gnu=static=stdc++ \
    CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc-posix \
    CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="-Ctarget-feature=+crt-static -Lnative=/mingw" \
    CARGO_BUILD_TARGET=x86_64-pc-windows-gnu
WORKDIR /src
