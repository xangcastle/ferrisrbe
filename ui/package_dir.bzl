"""Where a package of this module is in a test's runfiles."""

def runfiles_package_dir():
    """The package's directory relative to the main repository's runfiles, where a test starts.

    Returns:
      `../<repository>/<package>` when this module is a dependency, else the package.
    """
    repository = Label("//ui:package.json").workspace_root.removeprefix("external/")
    if repository:
        return "../{}/{}".format(repository, native.package_name())
    return native.package_name()
