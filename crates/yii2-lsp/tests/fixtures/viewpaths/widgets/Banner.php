<?php

namespace app\widgets;

use yii\base\Widget;

class Banner extends Widget
{
    public $redesign = false;

    public function getViewPath()
    {
        $path = __DIR__ . '/views';
        if ($this->redesign) {
            $path .= '/redesign';
        }
        return $path;
    }

    public function run()
    {
        return $this->render('banner');
    }
}
