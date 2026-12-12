<?php

namespace app\components;

class View extends \yii\web\View
{
    /** @var string Shown in the page header. */
    public $siteTitle = '';

    public function brand(): string
    {
        return $this->siteTitle;
    }

    protected function secret()
    {
    }

    private function hidden()
    {
    }
}
