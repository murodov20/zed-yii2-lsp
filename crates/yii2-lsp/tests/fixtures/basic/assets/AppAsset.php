<?php

namespace app\assets;

use yii\web\AssetBundle;

class AppAsset extends AssetBundle
{
    public $basePath = '@webroot';
    public $baseUrl = '@web';
    public $css = [
        'css/site.css',
        'css/missing.css',
        '//cdn.example.com/x.css',
    ];
    public $depends = [
        'yii\web\YiiAsset',
    ];
}
