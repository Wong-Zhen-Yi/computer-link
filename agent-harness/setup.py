"""Package the Computer Link CLI-Anything harness."""

from setuptools import find_namespace_packages, setup

setup(
    name="cli-anything-computer-link",
    version="0.1.0",
    description="Inspect Computer Link and its local performance logs",
    packages=find_namespace_packages(
        include=["cli_anything.*"],
        exclude=["*.skills", "*.tests"],
    ),
    package_data={"cli_anything.computer_link": ["README.md", "skills/SKILL.md"]},
    install_requires=["click>=8.1", "prompt-toolkit>=3.0"],
    extras_require={"test": ["pytest>=8"]},
    python_requires=">=3.10",
    entry_points={
        "console_scripts": [
            "cli-anything-computer-link=cli_anything.computer_link.computer_link_cli:main",
        ],
    },
)
