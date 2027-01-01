cmake_minimum_required(VERSION 3.16)
project(vinkje-dolphin VERSION 0.1.0 LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_AUTOMOC ON)

find_package(ECM REQUIRED NO_MODULE)
set(CMAKE_MODULE_PATH ${ECM_MODULE_PATH})
include(KDEInstallDirs)
include(KDECMakeSettings)

find_package(Qt6 REQUIRED COMPONENTS Core Network)
find_package(KF6 REQUIRED COMPONENTS KIO CoreAddons)

# Sync state emblems on files.
add_library(vinkjeoverlay MODULE overlay.cpp)
target_link_libraries(vinkjeoverlay PRIVATE Qt6::Core Qt6::Network KF6::KIOWidgets KF6::CoreAddons)
install(TARGETS vinkjeoverlay DESTINATION ${KDE_INSTALL_PLUGINDIR}/kf6/overlayicon)

# Right-click menu entries.
install(FILES vinkje.desktop DESTINATION ${KDE_INSTALL_DATADIR}/kio/servicemenus
        PERMISSIONS OWNER_READ OWNER_WRITE OWNER_EXECUTE GROUP_READ GROUP_EXECUTE WORLD_READ WORLD_EXECUTE)
