cmake_minimum_required(VERSION 3.16)
project(spotcore LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_AUTOMOC ON)

find_package(Qt6 REQUIRED COMPONENTS Core Gui Widgets Network WebEngineCore WebEngineWidgets)

set(SPOTCORE_ENGINE_NAME "spotcore-qt-engine" CACHE STRING "Installed browser helper executable name")
add_executable(spotcore-qt-engine main.cpp)
set_target_properties(spotcore-qt-engine PROPERTIES OUTPUT_NAME "${SPOTCORE_ENGINE_NAME}")
target_link_libraries(spotcore-qt-engine PRIVATE
    Qt6::Core Qt6::Gui Qt6::Widgets Qt6::Network Qt6::WebEngineCore Qt6::WebEngineWidgets)

set(SPOTCORE_APP_NAME "SpotCore" CACHE STRING "Application display name in Windows executable metadata")
if(WIN32)
    enable_language(RC)
    configure_file(engine.rc.in engine.rc @ONLY)
    target_sources(spotcore-qt-engine PRIVATE "${CMAKE_CURRENT_BINARY_DIR}/engine.rc")
endif()
