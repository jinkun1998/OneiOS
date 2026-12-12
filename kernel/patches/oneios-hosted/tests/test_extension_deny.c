#include <assert.h>
#include <string.h>

int main(void)
{
    assert(oneios_extension_path_denied("", "/System/Library/Foo") == 0);
    assert(oneios_extension_path_denied("PhotosFileProvider.appex", "/System/Library/ExtensionKit/Extensions/PhotosFileProvider.appex/PhotosFileProvider") == 1);
    assert(oneios_extension_path_denied("com.apple.CloudDocs.iCloudDriveFileProvider.appex", "/System/Library/PrivateFrameworks/CloudDocs.framework/PlugIns/com.apple.CloudDocs.iCloudDriveFileProvider.appex/com.apple.CloudDocs.iCloudDriveFileProvider") == 1);
    assert(oneios_extension_path_denied("MercuryPosterExtension.appex", "/System/Library/ExtensionKit/Extensions/MercuryPosterExtension.appex/MercuryPosterExtension") == 1);
    assert(oneios_extension_path_denied("PhotosFileProvider.appex,MercuryPosterExtension.appex", "/System/Library/ExtensionKit/Extensions/MercuryPosterExtension.appex/MercuryPosterExtension") == 1);
    assert(oneios_extension_path_denied("PhotosFileProvider.appex", "/System/Library/ExtensionKit/Extensions/Other.appex/Other") == 0);
    return 0;
}
