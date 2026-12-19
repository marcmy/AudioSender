# The `cmake` crate (0.1.58), which builds libopus, replaces CMake's default Release flags when
# it uses Visual Studio, and /O2 gets lost: libopus would be compiled without optimisation.
add_compile_options("$<$<CONFIG:Release>:/O2>")
